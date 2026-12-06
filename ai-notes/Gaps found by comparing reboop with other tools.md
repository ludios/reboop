Survey of 2026-12-04, comparing reboop with machine-manager (https://ludios.org/machine-manager/), kured, needrestart, nixos-needsreboot, nixpkgs' `system.autoUpgrade.allowReboot`, Ansible's reboot module, deploy-rs and molly-guard, then corrected by the reviews in ~/.ai-code-reviews/*/97e88a0365e2f5e2f53447e4ddfb2d6c8928a413. The user hasn't chosen among these ideas yet.

## Verified security problem: root's tmux client obeys the user's tmux server

`capture_server` in src/tmux.rs runs `tmux -S SOCKET display` and `list-panes` as root against every user's server, and a restore drives servers through their sockets as root too. A server makes a command client open files for it: with `set-hook -g after-list-panes 'set-buffer -b evil DATA ; save-buffer -b evil PATH'`, strace showed the `list-panes` client itself opening PATH (relative to the client's cwd) with O_WRONLY|O_CREAT|O_TRUNC (tmux 3.8). So any local user who runs a tmux server can make `reboop check` write a file of their choice as root (e.g. /root/.ssh/authorized_keys); `load-buffer` likely reads one the same way. Likely fix: run the tmux client as the server's owner (`setpriv --reuid --regid --init-groups`), since the script already reads the owner from `stat /proc/PID`.

## Work that reboop sees only indirectly

- Besides its process-name lists, reboop refuses for shutdown inhibitor locks, systemd jobs that last 5 seconds, nixbld processes, load and network traffic. It doesn't otherwise see plain SSH sessions, GNU screen, zellij, mosh, a VS Code remote server, `nohup` jobs or `systemd --user` services. Treating every process in a `session-*.scope` or `user@*.service` as work would block every machine: user managers always run dbus and the like, reboop's own login starts `user@0.service`, and tmux panes share their server's scope. So start with advisory reporting.
- VM guests and containers: reboop doesn't look for them, except a tmux server in another network namespace (src/tmux.rs). The `"ecc": "host"` setting shows that some machines are guests; whether their hosts are in machines.jsonl is unknown. `stop_services` (e.g. libvirtd with `onShutdown`) already gives a clean shutdown where one is enough.
- sftp-server is deliberately left off the copy list (src/processes.rs, above `COPY_PROGRAMS`): it serves sshfs mounts for as long as they're mounted.

## Whether a failed boot recovers without anyone at the console

- NixOS 26.11 added `boot.loader.systemd-boot.bootCounting` (nixos/doc/manual/release-notes/rl-2611.section.md in nixpkgs), and renamed entries to `nixos-<content-hash>.conf` (with a `+tries` suffix while counting). reboop finds the default by `isDefault` from `bootctl list --json`, but it shows the entry's id, which loses the generation number. Test fixtures in src/boot.rs and src/preflight.rs (`idle_facts`) use `nixos-generation-24.conf`.
- A Codex review reproduced bootctl 262.2 reporting `isDefault` for a preferred entry with no tries left, which systemd-boot skips for an older one. With boot counting on, preflight could then approve a generation that won't boot. Unverified here.
- `panic=N` and a runtime hardware watchdog cover only a kernel panic and a frozen kernel or PID 1. A boot stuck at the LUKS prompt (e.g. its initrd lacks networking) or in emergency mode needs a timeout that reboots, and a LUKS machine's fallback generation waits at the same prompt. Boot counting blesses an entry at boot-complete.target, so a health check (sshd reachable, say) has to be ordered before it. Read the running values with `cat /proc/sys/kernel/panic` and `systemctl show -p RuntimeWatchdogUSec -p RebootWatchdogUSec`; the next generation's can differ.

## Initrd lockout

bounce checks, before rebooting a LUKS machine, that ssh will accept the initrd's host key (`initrd::check_host_key`; doc/spec.md, Reboot step 1). It reads the key files that the default generation's `append-initrd-secrets` names, as they are on disk. At boot loader install time, the script copies them into the initrd on the ESP (systemd-boot), or into a separate `kernels/SYSTEM-secrets` file in each mirrored /boot (GRUB, install-grub.pl), so a key changed after that goes unseen; comparing the key file's mtime with the default entry's initrd (or secrets) file would catch most of that cheaply. The initrd's port, authorized keys and networking matter as much as its key, and are unchecked. `check` does neither this nor the `ip=` check.

## REBOOT column

src/facts.rs shows "new system" whenever the profile isn't the current configuration, so these gaps appear only after `nixos-rebuild switch`. It doesn't compare `kernel-params` (a regular file: compare contents, or compare /proc/cmdline with the default entry's options) or `firmware` (a link; activation already points firmware_class at the new path, so only drivers that loaded firmware earlier keep the old one). A needrestart-style test can't be "maps store paths outside the system closure": nix-shell and user profiles do that legitimately.

## Postflight

- `scrub()` in src/bounce.rs already fails for a `scrub_mounts` entry that isn't mounted; tmux restore checks panes' mounts. Other mounts and services that stopped without failing go unchecked. `catch` after a power cut has no "before" to diff against, so expected mounts or health checks in the config may suit better.
- Shutdown problems: query the outgoing boot by its id (bounce knows it), not `-b -1`. The journal holds "State 'stop-sigterm' timed out. Killing." and "Failed unmounting X."; systemd-shutdown's "Failed to unmount" comes after journald is killed, so it isn't there.

## Other problems in existing code that reviews reported (unverified)

From ~/.ai-code-reviews/gpt-6.2-sol+general/97e88a0365e2f5e2f53447e4ddfb2d6c8928a413: `check` doesn't do bounce's initrd address check; a GRUB mirror that isn't mounted drops out of preflight silently; the GRUB resolver ignores menu entry ids; the EFI `LoaderEntryDefault` variable and loader.conf's default are resolved in different orders by bootctl and systemd-boot; several commands (bounce, catch, stop, tmux stop, tmux start) can race on the pending capture, as reboop doesn't take a lock; a backward clock step can skip an overdue scrub.

## Not worth porting from machine-manager

Config management, package upgrades and fleet-wide `exec` belong to NixOS and deploy tools; machines.jsonl replaces the inventory, though not its tags.
