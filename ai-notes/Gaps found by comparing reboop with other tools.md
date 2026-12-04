Survey of 2026-12-04, comparing reboop with machine-manager (https://ludios.org/machine-manager/), kured, needrestart, nixos-needsreboot, nixpkgs' `system.autoUpgrade.allowReboot`, Ansible's reboot module, deploy-rs and molly-guard. None of these ideas is implemented yet; the user hadn't chosen among them.

## Work that reboop doesn't see

- Anything outside tmux that isn't on a process-name list: plain SSH sessions, GNU screen, zellij, mosh, a VS Code remote server, `nohup`/`setsid` jobs, `systemd --user` services. A generic test: processes in logind `session-*.scope` cgroups (other than reboop's own session and tmux servers), and running units in `user@*.service`.
- VM guests and containers (qemu, cloud-hypervisor, firecracker, `machinectl list`, docker/podman). Rebooting a host takes its guests down without their own checks; the `"ecc": "host"` setting suggests that the fleet has VMs. `rg -i 'qemu|nspawn|docker' src` finds only DMI/virt parsing.

## Whether a bad boot comes back by itself

- NixOS 26.11 added `boot.loader.systemd-boot.bootCounting` (rl-2611.section.md, line ~766 in /var/nixpkgs); it also renamed entries to `nixos-<content-hash>.conf`. reboop reads `bootctl list --json` `isDefault`, so the rename doesn't matter; only test fixtures in src/boot.rs use `nixos-generation-N.conf`.
- Boot counting only helps if a hung boot gets reset: kernel `panic=N` (xclank had `/proc/sys/kernel/panic` = 0) and a runtime hardware watchdog (xclank: `RuntimeWatchdogUSec=0`, `RebootWatchdogUSec=10min`, `/dev/watchdog0` present). Candidates for `check` to show.

## Initrd lockout

- reboop doesn't compare, before rebooting, the next initrd's SSH host key with known_hosts' `[ipv4]:initrd_ssh_port` entry. The key paths are in the default generation's `append-initrd-secrets` script (`cp -a /var/secrets/initrd/ssh_host_rsa_key ...` on xclank); the script copies the file at boot loader install time, so the file on disk can differ from what's in the ESP's initrd.

## REBOOT column

- src/facts.rs compares kernel, kernel modules, initrd and systemd. It doesn't compare `kernel-params` (a regular file in the toplevel: compare contents) or `firmware` (a link; noisy, since linux-firmware changes monthly). On xclank on 2026-12-04, booted and current firmware differed.
- needrestart-style idea: processes mapping store paths outside the current system's closure (units with `restartIfChanged = false`, user sessions, tmux servers keep old glibc/openssl after a switch).

## Postflight

- Diff before/after: mounts (`findmnt`) and running services, to catch a `nofail` mount or a by-hand service that didn't come back. reboop does this only for tmux panes' directories.
- Previous boot's shutdown from `journalctl -b -1`: units SIGKILLed after `stop-sigterm` timed out, "Failed to unmount". Phase durations (shutdown, POST + initrd, `systemd-analyze`) could go to a local JSONL log.
- Clock sync (`timedatectl show -p NTPSynchronized`): machine-manager probed clock offset; `scrub_every_days` uses the machine's clock.

## Smaller

- No lock against two concurrent `bounce`/`stop`/`tmux stop` runs on one machine.
- No out-of-band power (IPMI, smart plug, hosting API) for a machine that never comes back, and no `start` (Wake-on-LAN) to pair with `stop`.

## Not worth porting from machine-manager

Config management, package upgrades, inventory DB and tags, fleet-wide `exec`: NixOS, deploy tools, and machines.jsonl cover these.
