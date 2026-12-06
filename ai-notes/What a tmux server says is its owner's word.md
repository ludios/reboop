A tmux server does what its owner tells it, and stock tmux is enough for that: a hook (`set-hook -g after-list-panes ...`) makes the client that sent a command write or read a file, and a `command-alias` in ~/.tmux.conf puts other text in place of a command's output (both seen with tmux 3.8). So nothing that a server prints may reach root's shell unchecked, and reboop mustn't run a tmux client as anyone but the user whose server it is.

How reboop holds to that (fixed on 2026-12-06; before, every client ran as root):

- Every tmux client that root's session runs goes through `tmux_as` in `tmux::CLIENT_FUNCTIONS` (src/tmux.rs): as the server's user, and only if nobody but that user and root could have put a server at the socket (the socket is the user's; each directory above it is the user's or root's, and sticky or not writable by group and others). Capture takes the user from the server's process, restore and `tmux stop` from the capture; the rule on the socket is what makes either safe. Without it: a set-user-ID root program run through a symlink named `tmux: server` can hold a user's listening socket and so pass for root's server; and after a boot that empties /tmp, anyone can make /tmp/tmux-0/default before the restore.
- The server for a restore is started by the user's own `tmux new-session` in a PAM unit (`start_server` in src/resume.rs), in a directory that passed the same rule, at its real path.
- The client runs under `env -i` (this session's environment is none of the server's business) and so needs `-u`: to a client whose locale isn't UTF-8, tmux prints `_` for control characters (the listing's field separator) and for characters that aren't ASCII.
- Window and pane ids that a server prints are checked (`checked_id` in src/resume.rs) before they go into scripts that root runs.
- `check_pane` opens the terminal that the server names as the server's user (`as_user`), and takes only a number for the pane's pid.
- The zsh-spy archive that a pane's process holds open is read as the server's user (`process_facts` in src/tmux.rs): the server names the pid, and a process can hold a file open that its owner can't read (an `O_PATH` descriptor to another user's archive, say).
- VM tests: `tmux_clients_run_as_the_servers_owner` (hooks in tester's ~/.tmux.conf; root must not own what the clients write) and `tmux_sockets_that_others_could_take_over_are_refused`.

Known limits (not fixed):

- The rule on the socket trusts what `stat` says. A filesystem that a user mounts (FUSE with `allow_other` or `allow_root`, which needs `user_allow_other` in /etc/fuse.conf) can report any owner and mode.
- `check_pane` runs `ps -p PID` and `readlink /proc/PID/cwd` as root with the pid that the server names. The results are only compared, or shown to the operator.
- Names, commands and tmux's error messages reach the operator's terminal as the server gave them, control characters included (the Printer doesn't strip them).
- A server whose socket is right in a sticky directory (`tmux -S /tmp/mine`): between reboop's look and the user's own `tmux new-session` in the unit that starts the server, someone else can make a socket of that name. The user's own tmux has the same exposure there.
- When tmux is brought back, tmux's exit status 1 for `list-sessions` is taken to mean that nothing answers at the socket, though tmux also exits with 1 for a server of another version.

Consequences that someone may trip over: these servers show as unlistable, which blocks a bounce:

- one whose uid doesn't have a user name;
- one whose socket is in a directory that others can write to (and that isn't sticky);
- one whose socket root can't see (under a FUSE mount without `allow_root`, or an NFS home with root_squash), or is reached only through a group that the user holds without being in it in the group database;
- one whose socket's real path is longer than a socket address (107 bytes), though it was bound through a shorter symlinked path.
