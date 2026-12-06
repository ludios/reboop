A tmux server does what its owner tells it, and stock tmux is enough for that: a hook (`set-hook -g after-list-panes ...`) makes the client that sent a command write or read a file, and a `command-alias` in ~/.tmux.conf puts other text in place of a command's output (both seen with tmux 3.8). So nothing that a server prints may reach root's shell unchecked, and reboop mustn't run a tmux client as anyone but the user whose server it is.

How reboop holds to that (fixed on 2026-12-06; before, every client ran as root):

- Every tmux client goes through `tmux_as` in `tmux::CLIENT_FUNCTIONS` (src/tmux.rs): as the server's user, and only if nobody but that user and root could have put a server at the socket (the socket is the user's; each directory above it is the user's or root's, and sticky or not writable by group and others). Capture takes the user from the server's process, restore and `tmux stop` from the capture; the rule on the socket is what makes either safe. Without it: a set-user-ID root program run through a symlink named `tmux: server` can hold a user's listening socket and so pass for root's server; and after a boot that empties /tmp, anyone can make /tmp/tmux-0/default before the restore.
- The client runs under `env -i` (this session's environment is none of the server's business) and so needs `-u`: to a client whose locale isn't UTF-8, tmux prints `_` for control characters (the listing's field separator) and for every character that isn't ASCII.
- Window and pane ids that a server prints are checked (`checked_id` in src/resume.rs) before they go into scripts that root runs.
- `check_pane` opens the terminal that the server names as the server's user (`as_user`), and takes only a number for the pane's pid.
- A pid that the listing gives as a pane's has to be a child of the server's process (`pane_processes` in src/tmux.rs), since root reads the zsh-spy archive that the process holds open.
- VM tests: `tmux_clients_run_as_the_servers_owner` (hooks in tester's ~/.tmux.conf; root must not own what the clients write) and `tmux_sockets_that_others_could_take_over_are_refused`.

Still taken on a server's word (low severity; not fixed):

- `check_pane` runs `ps -p PID` and `readlink /proc/PID/cwd` as root with the pid that the server names. The results are only compared, or shown to the operator.
- Names, commands and tmux's error messages reach the operator's terminal as the server gave them, control characters included (the Printer doesn't strip them).
- A server whose socket is right in a sticky directory (`tmux -S /tmp/mine`): between reboop's look and the user's own `tmux new-session` in the unit that starts the server, someone else can make a socket of that name. The user's own tmux has the same exposure there.

Consequences that someone may trip over: a server whose uid doesn't have a user name, or whose socket is in a directory that others can write to (and that isn't sticky), or reached only through a group that the user holds without being in it in the group database, shows as unlistable, which blocks a bounce.
