A tmux server does what its owner tells it, and stock tmux is enough for that: a hook (`set-hook -g after-list-panes ...`) makes the client that sent a command write or read a file, and a `command-alias` in ~/.tmux.conf puts other text in place of a command's output (both seen with tmux 3.8). So nothing that a server prints may reach root's shell unchecked, and reboop mustn't run a tmux client as root.

Fixed on 2026-12-06:

- a950f471dab0: every tmux client runs as the server's owner (`tmux::as_user`; `client` in src/resume.rs; the `client` shell function in `capture_server`). The VM test `tmux_clients_run_as_the_servers_owner` covers it.
- 688b64e14b1f: the window and pane ids that a server prints went unquoted into scripts that root runs (`checked_id` in src/resume.rs).
- 43e214366be5: `check_pane` ran `stty -F` as root on the terminal path that the server named.

- 9176e48a67ac: the listing clients ran with the environment of reboop's SSH session. Without one, a client needs `-u`, or tmux prints `_` for control characters (the listing's field separator) and for every character that isn't ASCII.

Open, and worth fixing (from the reviews in ~/.ai-code-reviews/*/c4bd67573678350dcf7cae4cde401e18ed6b994e..43e214366be5ad7e8382a8af40d66999d69d624c): reboop doesn't check who is listening at a socket before it picks the client's user.

- Capture takes the user from the owner of the process that `ss` names "tmux: server" for the socket. A set-user-ID root program started through a symlink named `tmux: server` has that name and effective uid 0, and can hold a listening socket that the user made and serves from another process. (On NixOS the setuid wrapper execs the real program at once, which renames the process, so the opening is narrow there; elsewhere it isn't.) The check that the pid answering is the pid `ss` showed is the server's own word.
- Restore and `tmux stop` run the client as the user that the capture names. After a reboot that empties /tmp, another user can make /tmp/tmux-0/default (or any captured user's socket) first, and then gets a client with that user's privileges.
- A fix that covers both: send a client to a socket as user X only if the socket file is X's, and neither it nor any directory on the way to it (after `realpath`) can be replaced by anyone but X or root (each directory owned by X or root, and sticky or not writable by group and others). Then the client's user comes from the socket file, not from a process.

Still taken on a server's word (low severity; not fixed):

- `process_facts` in src/tmux.rs reads, as root, the zsh-spy archive of every pid that the listing gives as a pane's pid. A listing that names another user's shell (root's included) puts the command line that shell is running into the capture; if the line matches `resumable_commands`, a restore types it into a pane of the server that lied. Reading the archive only of a pid whose parent is the server's pid (`ps` already gives the ppid there) would close this.
- `check_pane` runs `ps -p PID` and `readlink /proc/PID/cwd` as root with the pid that the server names. The pid has to be a number, and the results are only compared, or shown to the operator.
- Names, commands and tmux's error messages reach the operator's terminal as the server gave them, control characters included (the Printer doesn't strip them).
