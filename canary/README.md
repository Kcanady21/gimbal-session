# gimbal-session canary

`canary/gimbal-session-canary` is a root script that tests `gimbal-session`
without touching Kyle's running desktop. It:

1. takes a writable btrfs snapshot of `/` at
   `/var/lib/machines/gimbal-canary-<timestamp>`;
2. scrubs credentials from the snapshot;
3. prepares a test user `gs`, installs the release binary, the user units,
   their slice drop-ins, `data/compat.toml` and the Gimbal session entry (all
   read as Kyle, from root-private copies), and masks services that make no
   sense in a container;
4. boots that snapshot with `systemd-nspawn`, using a picked private UID range
   and a private network. The only host path bound in is the render node;
5. runs `gimbal-session selftest` **twice in a row** as `gs` in a real logind
   session, capping every `systemd-run --pipe` output on the host;
6. writes a root-owned run record under `/var/lib/gimbal-session/runs/`;
7. copies the captures, as Kyle, into `/tmp/gimbal-s1-canary/<timestamp>/`;
8. deletes the container and the snapshot, and verifies nothing named
   `gimbal-canary-*` is left.

The `run`, `run-mango` and `run-gate` modes have a 15-minute (900 s) overall
watchdog; `run-apt` has 30 minutes (1800 s). `run`, `run-apt` and `run-mango`
exit 0 only when both `selftest` runs pass contract tests 1–10 (including S2's
6a–6e and S3's 10). `run-gate` exits 0 only when all four hook scenarios behave
as listed. The watchdog is a real hang detector, not a budget: the per-step
limits add up to less than it, so reaching it means something blocked.

Six fixed arguments are accepted: `run`, `run-apt`, `run-mango`, `run-gate`,
`cleanup`, `status`. Anything else (including an extra argument) exits 2. The
script reads no `$HOME`, `$XDG_*` or `$GIMBAL_*` from the caller: it sets
`PATH`, `LC_ALL`, `LANG`, `HOME=/root` and `umask 0077` itself.

## Install (Kyle)

From the repository root:

```sh
sudo install -o root -g root -m 0755 canary/gimbal-session-canary /usr/local/sbin/gimbal-session-canary
sudo install -o root -g root -m 0440 canary/sudoers /etc/sudoers.d/gimbal-session-canary
sudo visudo -c
```

`canary/sudoers` contains:

```
kyle ALL=(root) NOPASSWD: /usr/local/sbin/gimbal-session-canary run, /usr/local/sbin/gimbal-session-canary run-apt, /usr/local/sbin/gimbal-session-canary run-mango, /usr/local/sbin/gimbal-session-canary run-gate, /usr/local/sbin/gimbal-session-canary cleanup, /usr/local/sbin/gimbal-session-canary status
```

sudo-rs 0.2.13 documents that command arguments in `sudoers` "have to match
exactly" and that `"*"` can match trailing arguments. So the six fixed
arguments are restricted here, and the script's own argument check is a
second line of defence. `visudo -c` is the check; if sudo-rs rejects the
multi-command line, split it into lines, one per argument.

Remove everything with (**cleanup first**):

```sh
sudo -n /usr/local/sbin/gimbal-session-canary cleanup
sudo rm -f /etc/sudoers.d/gimbal-session-canary
sudo rm -f /usr/local/sbin/gimbal-session-canary
sudo visudo -c
```

## Use

```sh
sudo -n /usr/local/sbin/gimbal-session-canary status
sudo -n /usr/local/sbin/gimbal-session-canary run
sudo -n /usr/local/sbin/gimbal-session-canary run-apt
sudo -n /usr/local/sbin/gimbal-session-canary run-mango
sudo -n /usr/local/sbin/gimbal-session-canary run-gate
sudo -n /usr/local/sbin/gimbal-session-canary cleanup
```

`run-apt`, `run-mango` and `run-gate` are normally started by
`gimbal-session check-update` (or, for run-gate, by Part B's acceptance step),
which takes no arguments from the caller:

- `run-apt` computes the pending set itself with the same simulate `gimbal`
  uses, downloads the packages into a fresh random directory under
  `/var/cache/gimbal-session/` (root-owned, never the host cache), installs
  them offline inside the snapshot, then boots and runs the selftests.
- `run-mango` reads the staged build from the fixed path
  `~kyle/.local/state/gimbal-session/canary-input/mango/`, checks each file
  (`O_NOFOLLOW`-style regular-file test, 64 MiB bound, ELF magic), installs it
  into the snapshot's `/usr/bin`, then boots and runs the selftests.
- `run-gate` does not boot. It installs the `apt-gate` binary and the hook
  config into the snapshot, installs `data/test/gate-compat.toml` as the
  manifest, removes the snapshot's run records, builds two tiny local packages
  (`gimbal-gate-test-watched` 1–3 and `gimbal-gate-test-unwatched` 1–2), and
  proves four apt scenarios: a watched upgrade is refused; the same upgrade
  with `GIMBAL_SESSION_GATE=off` succeeds and logs the bypass; an unwatched
  upgrade succeeds; and a `chmod 000` manifest makes a new watched version
  succeed with the fail-open warning. It writes a normal run record with
  `mode` `run-gate` and a `gate.txt` of each scenario's apt status and hook
  line. `check-update` and `apt-gate` never treat a `run-gate` record as
  evidence that a version was tested.

`status` changes nothing. It requires root (otherwise it could not read the
snapshot tree reliably) and prints the machines, real btrfs subvolumes, result
directories, download directories and run records whose names start with the
fixed prefixes.

`cleanup` terminates leftover canary machines, deletes leftover snapshots
recursively, removes every `/var/cache/gimbal-session/debs-*` directory, and
removes a leftover staging directory from the old script. Result directories
under `/tmp/gimbal-s1-canary/` are kept, and so are the run records (the newest
20 are kept automatically). Old `/var/tmp/gimbal-canary-debs-*` directories are
reported but never removed by the script; a run refuses to start while one
exists, so Kyle can check and remove it by hand.

`run` starts by cleaning up old canary leftovers, so a crashed run does not
block the next one. A `flock` on the `/var/lib/machines` directory itself
prevents two runs (or a run and a cleanup) at once, without creating a lock
file outside the allowed paths.

## What the script may touch as root

- `/var/lib/machines/gimbal-canary-*` (create, scrub, delete);
- a temporary ACL entry on the 11:00.0 render node (removed in the exit trap
  and by `cleanup` if the trap could not run);
- `/run/gimbal-session-canary/` — root-owned, mode 0700, recreated each run.
  The log, the ACL uid record, the input copies and the selftest captures all
  live here. Nothing another user or the container controls is written here;
- `/tmp/gimbal-s1-canary/` — the parent must already be, or be created as, a
  real root:root mode 0755 directory; if anything else exists at that path the
  run stops and asks Kyle to remove it. The per-run `<timestamp>/` directory
  is created fresh by root, then chowned to Kyle; every file inside it is
  written by `setpriv --reuid=kyle … tee`, never by root. Root writes no file
  directly under `/tmp/gimbal-s1-canary/`;
- `/var/cache/gimbal-session/` — root:root mode 0755, created by root. If
  anything else exists at that path the run stops. Each `run-apt` creates a
  random `debs-XXXXXXXX/` directory there, root:root mode 0755, with
  `partial/` as `_apt:root` mode 0700 so apt keeps its sandbox. It is removed
  on every exit path and by `cleanup`. Older
  `/var/tmp/gimbal-canary-debs-*` directories are never removed by this
  script;
- `/var/lib/gimbal-session/runs/<timestamp>/` — root:root mode 0755 with
  root-owned 0644 files. This is the only persistent host write. Each run
  (pass or fail, every mode) writes one; the newest 20 are kept;
- the systemd-nspawn machine registration `gimbal-canary-*` (terminate).

It never writes to the host's `/etc`, `/usr`, `/home` or running units, and
never runs `systemctl` against host units except through `machinectl` and
nspawn's own scope. It never runs the built binary on the host: the binary
only runs inside the user-namespaced container. No host directory is bound
into the container; results come back only through capped `--pipe` captures.

Every `rm` and `btrfs subvolume delete` path is checked against the fixed
prefix first. Processes are stopped by PID, never by name pattern.

## Inputs (fixed paths)

The script reads only, **as Kyle**:

- `~kyle/Documents/03.) Code-Projects/gimbal-session/target/release/gimbal-session`
  (`~kyle` from `getent passwd kyle`, never `$HOME`);
- `~/Documents/03.) Code-Projects/gimbal-session/units/*.target` and
  `*.slice`;
- `~/Documents/03.) Code-Projects/gimbal-session/units/*.slice.d/*.conf`
  (S2's `session.slice.d/50-gimbal-session.conf`) and
  `units/*.service.d/*.conf` (S4's portal and ProtonPlus drop-ins);
- `~/Documents/03.) Code-Projects/gimbal-session/data/compat.toml` (S3's
  tested-version manifest, installed at
  `/usr/share/gimbal-session/compat.toml`);
- `~/Documents/03.) Code-Projects/gimbal-session/data/wayland-sessions/gimbal.desktop`
  (S3's session entry, installed at
  `/usr/share/wayland-sessions/gimbal.desktop`);
- for `run-mango` only, `~kyle/.local/state/gimbal-session/canary-input/mango/`,
  written by `check-update --mango` as Kyle. It must be a real directory of
  regular files: each is copied as Kyle, size-bounded to 64 MiB, checked for
  the ELF magic, and installed into the snapshot. The staging directory is
  never executed on the host.
- for `run-gate` only, `target/release/apt-gate`, `data/test/gate-compat.toml`
  and `data/apt/95gimbal-session-gate`, all read as Kyle with the same bounded,
  symlink-refusing copy. The test manifest watches only
  `gimbal-gate-test-watched`.

The binary, each unit and each drop-in are read with
`setpriv --reuid=kyle --regid=kyle --init-groups -- head -c <cap+1>` into the
root-private state directory. An empty or oversized copy aborts the run. Unit
names come from `find -type f` run as Kyle; each must match
`^[a-z0-9@._-]+\.(target|slice)$` before it is read, and each drop-in must
match `^[a-z0-9@._-]+\.slice\.d/[a-z0-9._-]+\.conf$`. A symlinked `units/`
directory therefore yields no names and aborts the run. `install` into the
snapshot uses only the root-private copies. The test fixtures (two fake
compositors, a fallback recorder, the app recorder, two autostart recorders and
the portal stub unit) are generated by the script into the snapshot, not read
from the host.

## Secrets scrubbed from the snapshot

The container is user-namespaced, but its root can read the snapshot's files
and test output comes back to Kyle. Before booting, the script:

- empties `/etc/shadow`, `/etc/shadow-`, `/etc/gshadow`, `/etc/gshadow-`;
- empties `/etc/NetworkManager/system-connections/` and removes
  `/var/lib/NetworkManager` (`secret_key`, leases);
- deletes `/etc/ssh/ssh_host_*_key` and `/etc/krb5.keytab`;
- removes and recreates `/root` (mode 0700);
- empties `/etc/ssl/private/` and removes `/etc/letsencrypt`;
- removes `/etc/ipsec.secrets`, `/etc/ipsec.d`, `/etc/swanctl`,
  `/etc/strongswan.d`, `/etc/wireguard`, and any `*charon*`, `*ipsec*` or
  `*swanctl*` files under `/etc` (Kyle's FIT VPN uses `charon-cmd`);
- removes `/var/lib/tailscale` (node private key) and
  `/usr/share/ollama/.ollama` (ollama's SSH key);
- removes `/etc/credstore` and `/etc/credstore.encrypted` (systemd
  credentials);
- removes `/etc/openfortivpn`, `/etc/forticlient`, `/var/lib/forticlient`,
  `/opt/forticlient`, `/etc/openvpn`, `/var/lib/openvpn`, and
  `/etc/ppp/*-secrets`;
- removes `/etc/gnome-remote-desktop`, `/var/lib/gnome-remote-desktop`,
  `/etc/ubuntu-advantage`, `/var/lib/ubuntu-advantage`;
- removes `/var/lib/docker/volumes`, `/var/lib/docker/swarm`,
  `/var/lib/containerd`, `/var/lib/lemonade` and `/var/lib/private`;
- removes `/var/lib/tpm`, `/var/lib/tpm2-tss`, `/etc/brlapi.key`,
  `/etc/cups/ssl` and `/etc/wpa_supplicant`;
- truncates `/etc/machine-id`, so the container gets its own ID;
- removes `/var/lib/sss`, `/var/lib/fprint`, `/var/lib/systemd/credentials`,
  `/var/lib/systemd/credential.secret`, `/var/lib/bluetooth` (link keys) and
  `/var/lib/samba/private`;
- removes `/etc/apt/auth.conf` and `/etc/apt/auth.conf.d/*`;
- runs a generic pass: deletes every regular file under 1 MiB under `/etc`,
  `/var/lib`, `/opt`, `/srv`, `/usr/local` and `/usr/share/ollama` whose
  contents contain `PRIVATE KEY-----`. The scan is one pipeline under a 180 s
  `timeout`; if it times out, the run stops before boot because the scrub
  would be incomplete.

It logs every path it scrubbed, and what it looked for and did **not** find,
so the run log is a complete report. `notes/S1.md` records the same list.

## Containers, users and the render node

- `systemd-nspawn --private-users=pick --private-users-ownership=auto` picks a
  65536-UID range because the host is already using UID range 0. The script
  reads `/proc/<leader>/uid_map` to learn the mapping and refuses to grant the
  ACL unless the captured `gs` uid is inside that range.
- `gs` gets the next free UID in the snapshot. Its files stay owned by that
  UID; nspawn's ownership shift makes them belong to `gs` inside.
- scenefx needs a GLES render node even on the headless backend. The script
  binds the node behind `/dev/dri/by-path/pci-0000:11:00.0-render` (resolved
  fresh each run) and adds `DeviceAllow=<node> rw` to the nspawn scope. It
  refuses anything ending in `03:00.0` (the headless AI card).
- Under user namespacing `gs` is not in the host's `render` group, so the
  script adds a temporary POSIX ACL for the mapped host UID. The exit trap
  removes it; `cleanup` also removes it if the trap did not run.
- The second graphical session for test 1 is a transient service with
  `PAMName=login`, `XDG_SESSION_TYPE=wayland`, running `/bin/sleep 600`. The
  selftest itself runs the same way, which is how it gets a real logind
  session while still propagating its exit status (`systemd-run --wait --pipe`).

## Masked in the container

Every host enablement symlink in the snapshot's
`/etc/systemd/system/*.wants/` and `*.requires/` is deleted. They are copies
of this host's enablement and would otherwise boot whatever Kyle has enabled;
the vendor wants in `/usr/lib/systemd/system/` stay.

Then these fixed names are masked with a symlink to `/dev/null` in
`/etc/systemd/system/`: `greetd.service`, `display-manager.service`,
`gdm.service`, `gdm3.service`, `sddm.service`, `lightdm.service`,
`ollama.service`, `ollama.socket`, `docker.service`, `docker.socket`,
`containerd.service`, `sunshine.service`, `NetworkManager.service`,
`NetworkManager-wait-online.service`, `wpa_supplicant.service`,
`snapper-timers.timer`, `snapper-cleanup.timer`, `apt-daily.timer`,
`apt-daily-upgrade.timer`, `unattended-upgrades.service`, `man-db.timer`,
`motd-news.timer`, `update-notifier-download.timer`, `e2scrub_all.timer`,
`fstrim.timer`, `systemd-oomd.service`, `tailscaled.service`,
`forticlient.service`, `openvpn.service`, `gimbal-firstboot.service`,
`gimbal-live-autologin.service`, `seatd.service`, `keyd.service`,
`cron.service`, `anacron.service`, `cups.service`, `cups.socket`,
`cups.path`, `cups-browsed.service`, `avahi-daemon.service`,
`avahi-daemon.socket`, `ModemManager.service`, `kdump-tools.service`,
`qemu-kvm.service`, `snapperd.service`, `grub-btrfsd.service`, and the
`cloud-init*` units.

Also everything whose file name matches `*ollama*`, `*docker*`, `*sunshine*`,
`*comfy*`, `*llama*`, `*gdm*`, `*sddm*`, `*lightdm*`, `*greetd*`, `*cups*`,
`*avahi*`, `*cloud-init*`, `*tailscale*` or `*forticlient*` in the snapshot's
system unit directories.

`greetd.service` is the one exception: it stays loadable (not masked) and gets
`/etc/systemd/system/greetd.service.d/99-canary.conf` with
`ConditionPathExists=/etc/gimbal-session/canary-never-start-greetd`, so it
skips at start but `systemctl show greetd.service -p ExecStart` still answers.
Contract test 10 needs that. If the unit is masked (as the S2 script did),
test 10 falls back to reading the vendor unit file and drop-ins, so the test
works with either script.

The system and user (`gs`) running-unit lists inside the container are
captured through `--pipe` so the review can see what actually started. The
snapshot keeps the host's `/etc/systemd/user/*.wants`, so global user units
may appear in `gs`'s list even though the host enablement symlinks under
`/etc/systemd/system` were removed.

## Dry-read: the exact root commands per step

This is the walkthrough of section 3.2 of the S1 brief with the r1 changes.
`<stamp>` is UTC `YYYYmmddTHHMMSSZ`; `<snap>` is
`/var/lib/machines/gimbal-canary-<stamp>`; `<state>` is
`/run/gimbal-session-canary`; `<out>` is `/tmp/gimbal-s1-canary/<stamp>`.

1. State: `install -d -m 0700 -o root -g root <state>` (or verify an existing
   one is a real root-owned 0700 directory); the same check refuses a symlink.
   Then `: > <state>/canary.log`.
2. Inputs, as Kyle: `getent passwd kyle`; `setpriv --reuid=kyle --regid=kyle
   --init-groups -- test -x <binary>`; `setpriv … -- head -c <cap+1> --
   <binary> > <state>/gimbal-session`; `setpriv … -- find <repo>/units
   -maxdepth 1 -type f \( -name '*.target' -o -name '*.slice' \) -printf
   '%f\n'`; the same `head` for each validated name into
   `<state>/units/<name>`; `setpriv … -- find <repo>/units -mindepth 2
   -maxdepth 2 -type f -name '*.conf' -printf '%P\n'` and the same `head` for
   each validated drop-in into `<state>/units/<slice>.d/<file>`.
3. Results parent: if `/tmp/gimbal-s1-canary` exists it must be a real
   `root:root` mode 0755 directory, otherwise the run refuses; if absent,
   `install -d -m 0755 -o root -g root /tmp/gimbal-s1-canary`. Then
   `mkdir -m 0700 /tmp/gimbal-s1-canary/<stamp>` and `chown kyle:kyle` the new
   directory. Root writes no file directly in the parent.
4. Snapshot: `btrfs subvolume snapshot / <snap>`.
5. Scrub: `: >` on shadow/gshadow files; `find … -mindepth 1 -delete` on
   NetworkManager profiles and `/etc/ssl/private`; `find … -name
   'ssh_host_*_key' -delete`; `rm -rf <snap>/root` + `mkdir -m 0700`; `rm -rf`
   on the VPN/credential paths listed above; `find <snap>/etc -maxdepth 4
   -type f \( -iname '*charon*' -o -iname '*ipsec*' -o -iname '*swanctl*' \)
   -delete`; `: > <snap>/etc/machine-id`; one bounded scan `find <trees>
   -type f -size -1048576c -print0 | timeout --kill-after=10 180 xargs -0
   grep -lZ -e 'PRIVATE KEY-----'`, then `rm -f` each listed file. A scan that
   times out stops the run before boot.
6. Prepare: `timeout … useradd --root <snap> --create-home --shell
   /bin/bash gs`; capture `gs`'s uid from `<snap>/etc/passwd`; `mkdir -p
   <snap>/var/lib/systemd/linger` + `: > …/gs`; `install -m 0755 -o root -g
   root <state>/gimbal-session <snap>/usr/bin/gimbal-session`; `install -m
   0644` every unit from `<state>/units/` into `<snap>/usr/lib/systemd/user/`;
   `install -d -m 0755` each `<state>/units/*.slice.d` and `install -m 0644`
   its `*.conf` into the matching directory under
   `<snap>/usr/lib/systemd/user/`; `: > <snap>/etc/gimbal-session/selftest-allowed`; write the fixtures and
   `gimbal-selftest-stub.service` with `cat` heredocs; delete every symlink
   under `<snap>/etc/systemd/system/*.wants` and `*.requires`; `ln -sfn
   /dev/null` for each masked unit; `timeout … chown -R <gs-uid>:<gs-uid>
   <snap>/home/gs`.
7. Render node: `readlink -f /dev/dri/by-path/pci-0000:11:00.0-render`;
   `systemd-nspawn … --bind=<node> --property="DeviceAllow=<node> rw"`; then,
   after reading `/proc/<leader>/uid_map`, `setfacl -m u:<mapped-uid>:rw
   <node>` (the uid must be inside the map).
8. Boot: `systemd-nspawn -b -D <snap> --private-users=pick
   --private-users-ownership=auto --private-network --machine=<machine>
   --bind=<node> --property="DeviceAllow=<node> rw"` (no results bind); wait
   with `machinectl show` and a `timeout … systemd-run --machine=… /bin/true`
   probe; create the second session and both selftest runs via
   `timeout … systemd-run --machine=… --property=PAMName=login --wait
   --pipe`, each piped through `head -c <cap>`; before the second run, stop a
   leftover `gimbal-selftest-1.service` from a timed-out first run with a
   `timeout`-wrapped `systemctl --machine=… stop`, and log it.
9. Captures, all through capped `--pipe`: `loginctl list-sessions`;
   `loginctl show-session <id> --property=Type --property=Class
   --property=State` for every session found; `systemctl --user
   --machine=gs@<machine> list-units --state=running` for `gs`'s user manager;
   `systemctl list-units --state=running` for the system manager. The exit
   code is `PIPESTATUS[0]` and is written next to the capture. All captures
   live in `<state>`. The selftest's own session is recorded by its test 1
   output (`selftest-*.out`); the external `loginctl` capture covers the
   second session the script creates.
10. Results: `setpriv --reuid=kyle --regid=kyle --init-groups -- tee --
    <out>/<name>` from the root-private captures. A symlink at the
    destination can only reach a file Kyle can already write.
11. Cleanup: `timeout … machinectl terminate <machine>`; wait up to 10 s for
    the leader, then `kill -KILL` it by PID; `setfacl -x u:<mapped-uid>
    <node>`; `btrfs subvolume delete -R <snap>`; remove nothing else under
    `/tmp`; verify with `machinectl list` and
    `find /var/lib/machines -name 'gimbal-canary-*'` + `btrfs subvolume show`.

## S3 modes and the run record

`run-gate` (all as root, no caller input, no boot):

1. Install `apt-gate`, `95gimbal-session-gate` and the one-package test
   manifest into the snapshot; remove the snapshot's
   `/var/lib/gimbal-session/runs/`.
2. Build `gimbal-gate-test-watched` versions 1, 2 and 3 and
   `gimbal-gate-test-unwatched` versions 1 and 2 with `dpkg-deb --build
   --root-owner-group`, install version 1 of each with the gate bypassed, then
   run the four scenarios. Watched version 3 exists because a reinstall of the
   same version is allowed by design and would not exercise fail-open.
3. Write `gate.txt`, `packages.txt` and a `run-gate` record; result `passed`
   only when every scenario matched.

`run-apt` (all as root, no caller input):

1. `apt-get -s -o Debug::NoLocking=1 --with-new-pkgs upgrade`, parsed exactly
   as `gimbal-session` parses it. Kernel packages (`linux-image-*`,
   `linux-headers-*`, `linux-modules-*`) are logged and then held inside the
   snapshot only.
2. `apt-get --download-only -o Debug::NoLocking=1 -o
   Dir::Cache::archives=/var/cache/gimbal-session/debs-<random>
   -o Dir::Cache::pkgcache= -o Dir::Cache::srcpkgcache=
   -o Dir::State::extended_states=<dir>/extended_states -o Dir::Log=<dir>
   --with-new-pkgs upgrade`. No `apt-get update`, no host cache, and apt's
   history/term logs and extended_states also go to the private directory, so
   the host's `/var/log/apt` and `/var/lib/apt/extended_states` are untouched.
   The run directory is root:root `0755` and `partial/` is `_apt:root` `0700`,
   so apt keeps its unprivileged download sandbox; there is no
   `APT::Sandbox::User=root` override.
3. The `.deb` files are copied into the snapshot's
   `/var/cache/apt/archives/`; `systemd-nspawn -D <snap> --machine=<machine>
   --private-users=pick --private-users-ownership=auto --private-network
   --pipe` runs `apt-mark hold <kernels>` and then
   `DEBIAN_FRONTEND=noninteractive apt-get --no-download --with-new-pkgs
   upgrade -y` without booting the container. If that upgrade fails, the run
   writes a `failed` record whose `failed-tests.txt` starts with
   `FAIL apt upgrade in the snapshot: <apt's last error line>`, captures the
   snapshot's package state, skips the boot, cleans up and exits 1.
4. `dpkg-query --admindir=<snap>/var/lib/dpkg -W -f
   '${Package}\t${Architecture}\t${Version}\n'` is captured before and after.

`libscenefx-0.5.so` is hand-installed and owned by no package, so no apt
entry can trigger a run. Every mode's snapshot carries the current copy, so
`run`, `run-apt` and `run-mango` all exercise it when Mango starts; a hand
replacement is covered only by running the canary or
`check-update --mango`. Nothing watches the file itself.

`run-mango` copies the staged `mango` (required), `mmsg` and `mangonag`
(optional) into the snapshot's `/usr/bin` as root `0755`, after reading them
as Kyle and checking size, `O_NOFOLLOW`-style regular-file status and ELF
magic.

Every run writes `/var/lib/gimbal-session/runs/<stamp>/` atomically: the
files are built in a sibling `.tmp-*` directory, then renamed. It holds:

- `result` — `passed` or `failed`;
- `mode` — `run`, `run-apt`, `run-mango` or `run-gate`;
- `started`, `finished` — UTC `YYYY-MM-DDTHH:MM:SSZ`;
- `packages.txt` — the snapshot's full `dpkg-query` list after the install;
- `mango.sha256` — `run-mango` only;
- `gate.txt` — `run-gate` only: `scenario N apt=<status> hook=<lines>`;
- `failed-tests.txt` — every `FAIL ...` line from both selftest captures, or
  the failed run-gate scenarios.

A `run-gate` record is never evidence that a package version passed the
contract tests. Both `check-update` and the apt backstop ignore it.

The directories are root:root `0755`, the files root:root `0644`. The newest
20 records are kept. `gimbal-session check-update` trusts a record only when
every directory and file on the path is root-owned and not group- or
world-writable, so a record written by the user can never count.

## Known limits

- S1's Part C, S2's Part B and S3's Part B have run. S4's `run-gate`, the new
  service drop-ins and the contract-test-5 portal check are Part A until the
  review and Kyle's install of the batched script and sudoers rule. The result
  parent keeps its historical `/tmp/gimbal-s1-canary/` name; final captures are
  copied into `notes/S4-final/` after Part B.
- The time limits for `run-apt` (1800 s), `run-mango` (900 s) and `run-gate`
  (900 s) are provisional; Part B measures them.
- The container has no network and no VT, so greetd and the live DRM/seat
  proof are out of scope here (S3/S5).
- r1 deletes every host enablement symlink under
  `<snap>/etc/systemd/system/*.wants` and `*.requires`. That is deliberate
  (boot an allowlist, not a denylist), but Part C must confirm the container
  still reaches `multi-user.target`; if it does not, the fix is a review
  decision, not a quiet exception.
- GNU `find -size -1M` rounds file sizes up and would match only empty files,
  so the private-key pass uses the exact byte limit `-1048576c`.
- Result capture is `systemd-run --pipe` only; there is no shared directory
  between host and container any more.
