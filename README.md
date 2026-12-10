# reboop

Reboots NixOS machines over SSH, carefully:

- It refuses to reboot while its checks find work that a reboot would interrupt, or a problem with the next boot.
- It unlocks LUKS from the initrd, and shows how the machine came back.
- It can bring back what was running in tmux, and it scrubs btrfs.

[doc/spec.md](doc/spec.md) has the details that this README leaves out.

## Commands

`HOSTNAME` is a machine's `hostname` in `machines.jsonl`. Each command's `--help` gives its options. A command exits with status 0 if all went well, 2 if a machine wasn't okay to reboot (or to shut down, or to have its tmux servers stopped), or 1 if anything else went wrong (even if a machine also wasn't okay to reboot).

| Command | What it does |
| --- | --- |
| `reboop check [HOSTNAME...]` | For each machine (by default, all of them): whether it's okay to reboot, and why it needs a reboot, if it does. Reboots nothing. |
| `reboop bounce HOSTNAME` | Reboots the machine if it's okay to, and sees it back up: see [What `bounce` does](#what-bounce-does). |
| `reboop catch HOSTNAME` | Steps 4 to 7 of `bounce`, for a machine that was rebooted some other way (by hand, or by a power cut), or whose bounce was cut short. If the machine is already up, checks the boot it's in. |
| `reboop stop HOSTNAME` | Steps 1 and 3 of `bounce`, but powers the machine off (`systemctl poweroff`) instead of rebooting it, then waits until it stops accepting SSH. |
| `reboop tmux list HOSTNAME`<br>`reboop tmux stop HOSTNAME`<br>`reboop tmux start HOSTNAME` | Shows, saves and kills, or brings back what's in the machine's tmux servers: see [tmux](#tmux). |
| `reboop set-luks-password HOSTNAME` | Stores the machine's LUKS password: see [Setup](#setup). |
| `reboop get-luks-password HOSTNAME` | Prints the machine's stored LUKS password. |

## What `bounce` does

1. Checks that the machine is okay to reboot: see [What makes reboop refuse](#what-makes-reboop-refuse).
2. If there's a LUKS device beneath `/` (only one is supported), checks that:
   - the stored password still opens it;
   - if the initrd takes static IPv4 addresses (`ip=`), one of them is the machine's `ipv4`;
   - ssh will accept the initrd's host key, which the boot loader copies into the initrd from the machine (`boot.initrd.secrets`, as `boot.initrd.network.ssh.hostKeys` sets it). ssh decides, through one more login to the machine, which runs its `sshd` with the initrd's keys. If ssh won't accept the key, reboop shows the initrd's keys as known_hosts lines; if reboop can't tell which key the initrd's sshd will offer (there isn't any SSH private key among the secrets, or there are several of a type), it warns and goes on.
3. Stops the machine's `stop_services` (e.g. PostgreSQL), in order, each along with the active units that would start it again (its `TriggeredBy=`, such as socket and timer units). Then it checks again (apart from load and network traffic, which stopping services changes), saves what's in tmux, and reboots.
   - If a `systemctl stop` fails, or the machine is no longer okay to reboot, reboop doesn't reboot. It lists the units that it stopped, and leaves them stopped. The service whose stop failed, and the units that trigger it, may be stopped too.
4. Unlocks LUKS, if there is any, by SSHing into the systemd initrd.
5. Once it can SSH into the machine, waits up to 3 minutes for systemd to finish starting, then shows:
   - kernel errors and failed units;
   - whether the expected NixOS system and kernel came up.
6. Brings back what was in tmux, if a capture is pending: see [tmux](#tmux).
7. Scrubs btrfs, if a scrub is due, which can take hours: see [Scrubs](#scrubs).

## What makes reboop refuse

`reboop check` shows these reasons for every machine, and `bounce` and `stop` refuse if there are any. [doc/spec.md](doc/spec.md#preflight) lists the programs and rules in full.

- **Boot loader**: in systemd-boot, or in GRUB in any one of the mirrored /boot directories, there's no default entry, or it wouldn't boot the system profile, or a kernel or initrd file that it names is missing. Or the UEFI firmware has a one-time boot entry set (`BootNext`, whatever it points to), or is set to open its setup.
- **btrfs**: a scrub (which would hang shutdown), a balance or other exclusive operation, a missing device, or a device that has had errors.
- **Disks**: SMART reports a problem with a disk beneath btrfs, or doesn't answer in time. This is checked only where smartmontools is installed, and a disk in standby isn't woken to check it.
- **Work in progress**:
  - a Nix command or build, or switch-to-configuration;
  - a copy or transfer (e.g. rsync, cp, dd, `rclone copy`, or a btrfs send or receive);
  - cryptsetup, or a disk tool (e.g. fsck, mkfs, or a partitioner);
  - a tmux server, unless the machine's `tmux` setting is `resume` and every pane is idle or resumable: see [tmux](#tmux);
  - an inhibitor lock that blocks shutdown (see `systemd-inhibit`), or a systemd job that lasts through a 5-second sample.
- **Limits**: network traffic over `max_network_transfer_bytes_per_sec`, a 1-minute load average over `max_load_average_1min`, or a root filesystem that's `root_full_percent` (97% by default) full or more. The NET column shows a machine's network traffic, whether or not it's over the limit, in MB/s (1 MB is 1,000,000 bytes) with two decimals, so anything less than 5,000 bytes per second shows as `0.00`. That traffic is the bytes that the interfaces other than loopback received plus sent, per second, during a sample of about 5 seconds; traffic that passes through more than one interface, as through a VPN or a bridge, counts once for each. `--json` has it in bytes per second, as `facts.network_bytes_per_sec`.

## What else `reboop check` shows

Why a machine needs a reboot, if it does:

- The system profile isn't the active configuration (as after `nixos-rebuild boot`).
- The profile has a new or rebuilt kernel, kernel modules or initrd, compared with what booted.
- The profile has a new or rebuilt systemd, compared with the one that PID 1 runs.

Whether `nixos-rebuild switch` or `boot` would change the system profile. `bounce` warns if so, but goes ahead.

- reboop finds that out by evaluating the toplevel of `<nixpkgs/nixos>`, with `nixos-config` from the machine's NIX_PATH (`nix.nixPath`). If `/etc/nixos/flake.nix` exists, this evaluation fails (shown as `?`), which doesn't make reboop refuse. A flake elsewhere isn't noticed.
- The evaluation builds nothing, but it downloads the sources that the configuration fetches, like a rebuild would, and it can take a GB or more of the machine's RAM.
- reboop gives up on the evaluation after 30 seconds (shown as `?`), so that an overloaded machine or a slow disk doesn't hold up `check` or `bounce`.
- `"check_rebuild": false` turns it off.

In the CPU column, how many cores the machine has, in all its sockets, not counting a core's extra threads (SMT, or Hyper-Threading), nor a core that's offline. In the MODEL column, the CPU's model number, from the first `model name` in `/proc/cpuinfo`, along with any of the words `HX`, `MAX`, `MAX+` and `PRO` (in any case) right before it, and its version (like `v4`) if that comes right after it: e.g. `9950X3D` for `AMD Ryzen 9 9950X3D 16-Core Processor`, `HX PRO 370` for `AMD Ryzen AI 9 HX PRO 370 w/ Radeon 890M`, `i5-6500` for `Intel(R) Core(TM) i5-6500 CPU @ 3.20GHz`, or `E5-2680 v4` for `Intel(R) Xeon(R) CPU E5-2680 v4 @ 2.40GHz`. reboop takes the model number to be the first word that has a digit and 3 characters or more, other than an ordinal (like the `13th` of `13th Gen`), a word with a `.` (like a clock speed), and qemu's words like `EPYC-Rome-v4`, `E312xx` and `32-bit`. Where the model doesn't have such a word, as where a VM's hypervisor shows a generic model, the column shows `?` and the model without `AMD`, `Intel`, `Processor` or trademark signs, and with only the first item of what's in its parentheses: e.g. `? EPYC-Rome` for `AMD EPYC-Rome Processor`, or `? Xeon Skylake` for `Intel Xeon Processor (Skylake, IBRS)`. A VM shows the model that the hypervisor shows it, which may be the host's. Both columns show `?` where reboop couldn't read the CPU (it then warns), as on 64-bit ARM, where `/proc/cpuinfo` doesn't name the model. `--json` has the CPU as `facts.cpu` (null where reboop couldn't read it), with `cores`, and `model` as `/proc/cpuinfo` gives it. Nothing in the CPU and MODEL columns is a reason to refuse.

In the RAM (GiB) column, where the installed RAM goes, as four numbers in GiB, like `64 - 1 - 0.4 - 1.2`: the installed RAM, and then what each of three things keeps of it. What's left is the total usable RAM (`/proc/meminfo`'s MemTotal), 61.4 GiB in this example. Each number is rounded by itself, so subtracting the numbers as shown can give 0.1 or 0.2 more or less than the total usable RAM.

- The installed RAM is the sizes of the memory modules, added up, as the firmware's DMI table gives them. On a VM, it's the RAM that the hypervisor says it gave. Every memory device in the table counts, so the number is too high if one of them isn't RAM, like a persistent memory module.
- The second number is what the firmware set aside as the video memory of an integrated GPU, which a firmware setting usually decides: an AMD one's VRAM, as the amdgpu driver sizes it, or an Intel one's "Graphics Stolen Memory", which the i915 driver claims in `/proc/iomem`. It's 0 if the machine doesn't have such a GPU, and also if the GPU's driver doesn't tell, as when the driver isn't loaded, or when it's i915 with a GPU from Meteor Lake on (i915 doesn't claim their stolen memory there). The video memory then counts in the third number.
- The third number is what else the firmware didn't hand to Linux as RAM, such as what it keeps for its own code and tables: the installed RAM, less the "System RAM" in `/sys/firmware/memmap`, less the second number.
- The fourth number is what Linux was handed as RAM but doesn't count in MemTotal: normally, mostly its record of every page (64 bytes per 4 KiB page, which is 1.56% of the RAM) and its own code. On a VM, what a memory balloon holds counts here too.

Each number is rounded to one decimal, and the `.0` of a rounded number isn't shown, so anything less than 0.05 GiB shows as `0`. Where reboop couldn't make the split (it then warns), because it couldn't read one of the sizes, or because they don't fit inside each other (as they may not after RAM was added to a VM while it ran), the cell has only the total usable RAM, like `? = 61.4`. It's `?` where reboop couldn't read that either. `--json` has the sizes in bytes: the total usable RAM as `facts.mem_total_bytes`, and the other four in `facts.ram` (which is null where reboop couldn't make the split), as `installed_bytes`, `gfx_bytes`, `firmware_bytes` and `kernel_bytes`. Nothing in the RAM (GiB) column is a reason to refuse.

In the ECC column, whether the RAM uses ECC, as the kernel's EDAC drivers say: `yes` (in green), `no` (in yellow), or `?` where the driver doesn't say (Intel's ie31200_edac, for Xeon E3, E-2100 and E-2200, and for 12th- to 14th-generation Core on W680) or where reboop couldn't read what it says (reboop then warns). It's blank where EDAC didn't find any DIMM with a mode, as where Linux hasn't registered an EDAC memory controller: ECC is off, or Linux doesn't have an EDAC driver for the memory controller (as in most VMs). On a machine whose `ecc` is set to `no`, which says that its RAM doesn't use ECC, the ECC column shows `no` (in yellow) in place of a blank, and in place of a `?` where the driver doesn't say of any DIMM whether it corrects errors. If the memory controllers counted errors since their counters were last reset (normally at boot), the ECC column shows how many instead, in yellow: e.g. `1 UE,3 CE` (uncorrected, corrected). Where reboop could read what EDAC says, and EDAC didn't count any errors, the ECC column shows `host`, in green, on a VM (as `systemd-detect-virt --vm` tells) whose `ecc` is set to `host`, which says that its host's RAM uses ECC. `--json` has the kind of VM as `facts.virtualization` (e.g. `kvm`, or `none` if the machine isn't a VM). Nothing in the ECC column is a reason to refuse.

On a terminal, the table shows up right away and fills in as the machines answer, with a spinner where an answer isn't in yet: in OKAY until a machine's facts are in, and in REBUILD until its evaluation ends. But if TERM is `dumb`, or while the table is too tall for the terminal, the table is left out until every machine has answered.

Below the table, `reboop check -v` (or naming machines, as in `reboop check HOSTNAME`) prints the details: each reason not to reboot, in full; what a rebuild would change, or why the evaluation failed; and why a machine couldn't be checked.

## tmux

With the default `"tmux": "block"`, any tmux server makes reboop refuse.

With `"tmux": "resume"`, right before taking the machine down, reboop saves what's in its tmux servers, and brings that back once the machine is up again (after a `stop`, at the `catch`):

- every session, window and pane, with the windows' names and layouts;
- the directory where each pane's command was typed or started (or, for an idle pane, its current directory);
- each pane's command, if one of the machine's `resumable_commands` matches it. Idle panes come back idle.

reboop learns which command line was typed into a pane's zsh by reading the archive that this zsh holds open, so the zsh must load [zsh-spy](https://github.com/ludios/zsh-spy).

### `resumable_commands`

- Each one is a regular expression (in the syntax of Rust's regex crate) that has to match the whole command line: `"yt-dlp .*"`, not `"yt-dlp"`.
- A pane started with a command rather than a shell (`tmux new-window 'sleep 600'`) is matched as tmux quotes that command: `"sleep 600"`, with the quotes.

A command runs again from the start, without what was set by hand in the old shell (like variables and functions), and without the pane's scrollback. So only commands that can start over belong in `resumable_commands`.

### What makes reboop refuse, even with `resume`

- A pane running a command that no pattern matches, or that's a reason to refuse in its own right, like a copy.
- A pane whose command reboop can't know, for example because it runs in a shell that has no zsh-spy archive, or because HIST_IGNORE_SPACE hid the line.
- A pane whose shell has a job that hasn't ended: in the background, stopped with Ctrl-Z, or brought back with `fg`. ([doc/spec.md](doc/spec.md#preflight) describes the one exception, for a job that was stopped with Ctrl-Z and then brought back with `fg`.)
- A pane whose command's directory is gone.
- A server that can't be listed, as when its tmux is another version than the machine's, or it's in a container's network namespace, or its socket is where a user other than its owner could put another server in its place, as in a directory that others can write to and that isn't sticky (reboop talks to a tmux server as its owner, so as root only to root's own, and only at a socket that nobody else could have taken over); or its owner's uid doesn't have a user name.

### Saved captures

- `check` and `tmux list` save a capture of what they find in the servers, and `bounce`, `stop` and `tmux stop` save one right before taking the servers down. The captures are on the machine in `/var/lib/reboop/tmux/`, and only root can read them, as they hold users' command lines.
- `bounce`, `stop` and `tmux stop` mark their capture as pending, if there's anything in it, for step 6 of `bounce` (or `catch`, or `tmux start`) to bring back.
- A pending capture is brought back whatever the machine's `tmux` setting.

### `reboop tmux`

- `list HOSTNAME` shows each pane's directory and command, and whether it's resumable.
- `stop HOSTNAME` saves what's in the servers and kills them (their processes get SIGHUP, and one that ignores it keeps running), for `start` to bring back: e.g. around upgrading tmux. It refuses if a pane is neither idle nor resumable, or if a server can't be listed, whatever the `tmux` setting.
- `start HOSTNAME` brings back the pending capture.
- `--saved FILE` makes `list` show, or `start` bring back, another capture saved on the machine: e.g. after a restore was cut short (which isn't repeated by itself), or the last check's after a crash. Sessions whose names are taken are left alone.

## Scrubs

After the reboot, reboop scrubs each btrfs filesystem mounted at one of `scrub_mounts`, and waits for the scrub to end. It shows the progress, and fails loudly on errors. It skips a filesystem if both:

- `btrfs scrub status` says that the latest scrub finished clean;
- reboop recorded a clean scrub of it less than `scrub_every_days` (14 by default) days ago.

reboop records a clean scrub as the modification time of `/var/lib/reboop/last-clean-scrub/UUID` (named by the filesystem's UUID) on the machine. A scrub that isn't clean removes the file.

- Delete the file to get a scrub at the next `bounce` or `catch`.
- Touch it to put the next scrub off (as long as `btrfs scrub status` says that the latest scrub finished clean): `scrub_every_days` then counts from now.

## Setup

- **Install**: `cargo install --locked --path .` in this repository.
- **Machines and limits**: in `~/.config/reboop/` (or `$XDG_CONFIG_HOME/reboop/`). [doc/spec.md](doc/spec.md#configuration-file) has examples.
  - `defaults.json` (JSON5) has the settings for every machine.
  - `machines.jsonl` has a JSON object per line: a machine's `hostname` (the name that the machine calls itself, or a longer name that starts with that name and a dot), its `ipv4`, its `ecc` if it has one (which only machines.jsonl can set), and any settings that replace the defaults. (`resumable_commands` are added to the defaults' instead.)
  - `ssh_port`, `initrd_ssh_port`, `scrub_mounts`, `max_network_transfer_bytes_per_sec` and `max_load_average_1min` have no built-in default, so each must be set in one of the two files. `ssh_port` and `initrd_ssh_port` must differ.
- **SSH**: reboop logs in to the machine as root with your `ssh` program, without prompting (`BatchMode=yes`), and never accepts a new host key, whatever your ssh config says. known_hosts must already have these keys, normally under `ipv4` (or `[ipv4]:port` for a port other than 22):
  - the machine's, at its `ssh_port`;
  - if there's LUKS, the initrd's, at its `initrd_ssh_port`. The machine's systemd initrd must have networking and an SSH server that lets root in.
- **LUKS passwords**: `reboop set-luks-password HOSTNAME` asks for the password (with systemd-ask-password, so it needs a terminal), checks over SSH that it opens the LUKS device beneath `/`, and stores it in the `luks/` directory beside the config files.
  - It's encrypted with a key derived from an `ssh-keygen -Y sign` signature, made with the key of yours that `luks_signing_key` names (`~/.ssh/id_ed25519.pub` by default): an Ed25519 or RSA private key file, or a public key file whose private key is in ssh-agent.
  - So the password files can be decrypted on any computer that can sign with that key.

## Contributing

Well-conceived pull requests by humans or frontier LLMs are welcome. Please provide the motivation and some evidence that it solved something, when possible. 
