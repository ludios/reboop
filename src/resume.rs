//! Bringing back what was in a machine's tmux servers (see [`crate::tmux`])
//! after a reboot, or after `reboop tmux stop`: the captures that reboop
//! saves on the machine, and recreating what one of them describes.

use crate::config::{self, Machine, TmuxPolicy};
use crate::deadline::Deadline;
use crate::facts;
use crate::human::Style::Red;
use crate::printer::{Printer, indented_list};
use crate::ssh::{OPEN_TIMEOUT, QUICK, Session, Ssh, shell_quote};
use crate::tmux::{self, CommandPatterns, Pane, Running, Server, TmuxSession, Verdict, Window, count, location};
use anyhow::{Context, Result, anyhow, bail};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::thread::sleep;
use std::time::Duration;

/// Where captures are saved on a machine: one file per capture, named by
/// when it was taken and what for (see [`Capture::file_name`]).
pub const DIR: &str = "/var/lib/reboop/tmux";

/// A link in [`DIR`] to the capture taken right before reboop took the
/// machine's tmux servers down, until bringing them back is tried.
const PENDING: &str = "/var/lib/reboop/tmux/pending";

/// How many captures are kept in [`DIR`]; older ones are deleted when a
/// capture is saved, except the one that's pending.
const KEEP: usize = 200;

/// How long mounts in progress get to finish before the servers are
/// brought back.
const MOUNT_TIMEOUT: Duration = Duration::from_secs(10 * 60);

const MOUNT_INTERVAL: Duration = Duration::from_secs(2);

/// How long a tmux server started as its user gets to answer at its socket.
const SERVER_TIMEOUT: Duration = Duration::from_secs(15);

/// How long a pane's shell gets to reach its prompt.
const PROMPT_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a server gets to exit once asked to.
const STOP_TIMEOUT: Duration = Duration::from_secs(15);

/// The width and height of a session as it's recreated: room for 200 panes,
/// split off one below another, before each window's layout sizes them.
/// (A client resizes it on attaching anyway.)
const STAGING_SIZE: u32 = 400;

/// The tmux buffer that commands are pasted through.
const BUFFER: &str = "reboop-resume";

/// What a capture was taken for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Purpose {
    /// A look at what's running, by `reboop check` or `reboop tmux list`
    Check,
    /// A reboot by `reboop bounce`
    Reboot,
    /// A shutdown by `reboop stop`
    Shutdown,
    /// `reboop tmux stop`
    TmuxStop,
}

impl fmt::Display for Purpose {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Purpose::Check => "check",
            Purpose::Reboot => "reboot",
            Purpose::Shutdown => "shutdown",
            Purpose::TmuxStop => "tmux-stop",
        })
    }
}

/// What was in a machine's tmux servers at some point.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Capture {
    pub captured_at: Timestamp,
    /// The boot it was taken in: see [`facts::boot_id`].
    pub boot_id: String,
    pub purpose: Purpose,
    pub servers: Vec<Server>,
}

impl Capture {
    /// A capture of `servers` taken now, in boot `boot_id`, for `purpose`.
    pub fn new(purpose: Purpose, boot_id: &str, servers: Vec<Server>) -> Capture {
        Capture { captured_at: Timestamp::now(), boot_id: boot_id.into(), purpose, servers }
    }

    /// Whether it was taken for a reboot or shutdown during the boot
    /// `boot_id`: then if that's the current boot, the machine didn't go
    /// down after all.
    pub fn outlived(&self, boot_id: &str) -> bool {
        matches!(self.purpose, Purpose::Reboot | Purpose::Shutdown) && self.boot_id == boot_id
    }

    /// Its file name in [`DIR`], like "20261107T063228.512Z.reboot.json",
    /// which sorts by time.
    pub fn file_name(&self) -> String {
        let millis = self.captured_at.as_millisecond().rem_euclid(1000);
        format!("{}.{millis:03}Z.{}.json", self.captured_at.strftime("%Y%m%dT%H%M%S"), self.purpose)
    }

    /// Every pane in every server that could be listed, with its server
    /// and location (see [`tmux::location`]).
    fn panes(&self) -> impl Iterator<Item = (&Server, String, &Pane)> {
        self.servers.iter().flat_map(|server| server.panes().map(move |(location, pane)| (server, location, pane)))
    }

    /// What would be run again, one line per pane for people, given the
    /// commands that `patterns` allow: "at's work:0.1 in /data: rsync ...".
    pub fn resumable(&self, patterns: &CommandPatterns) -> Vec<String> {
        // Once each: a window linked into several sessions is in each.
        let mut seen = HashSet::new();
        self.panes()
            .filter(|(server, _, pane)| seen.insert((server.pid, &pane.id)))
            .filter_map(|(server, location, pane)| match tmux::verdict(pane, patterns) {
                Verdict::Resume(command) => Some(format!("{}'s {location} in {}: {command}", server.user, pane.cwd)),
                Verdict::Idle | Verdict::Block(_) => None,
            })
            .collect()
    }

    /// "2 tmux servers with 3 sessions and 8 panes", or "no tmux servers"
    pub fn counts(&self) -> String {
        if self.servers.is_empty() {
            return "no tmux servers".into();
        }
        let sessions = self.servers.iter().map(|server| server.sessions.len()).sum();
        let panes = self.panes().count();
        format!("{} with {} and {}", count(self.servers.len(), "tmux server"), count(sessions, "session"), count(panes, "pane"))
    }
}

/// Saves `capture` on the machine, in [`DIR`] under its file name, for root
/// only, deleting all but the latest [`KEEP`] captures there (and the one
/// that's pending); and if `pending`, points [`PENDING`] at it.  Returns the
/// file's path.
pub fn save(session: &mut Session, capture: &Capture, pending: bool) -> Result<String> {
    let name = capture.file_name();
    let json = serde_json::to_string_pretty(capture)?;
    let link = if pending { format!("ln -sfn {name} {PENDING}\n") } else { String::new() };
    // Written whole and synced before it's named, so that a crash leaves
    // either the capture or nothing
    let script = format!(
        "set -e\numask 077\nmkdir -p {DIR}\ntmp=$(mktemp {DIR}/.capture.XXXXXX)\ntrap 'rm -f \"$tmp\"' EXIT\nprintf %s {} >\"$tmp\"\nsync \"$tmp\"\nmv \"$tmp\" {DIR}/{name}\n{link}sync {DIR}\n\
         keep=$(readlink {PENDING} 2>/dev/null || true)\nls -1 {DIR}/*.json | head -n -{KEEP} | grep -vxF \"{DIR}/$keep\" | xargs -r rm -f",
        shell_quote(&json)
    );
    session.run_ok(&script, QUICK).context("failed to save the tmux capture")?;
    Ok(format!("{DIR}/{name}"))
}

/// Tells the user that `capture`, taken on `machine`, was saved at `path`
/// (see [`save`]); which reboop command the user has to run to bring tmux
/// back, unless `capture` was taken for a reboot by `reboop bounce`, which
/// brings tmux back itself; and which of the commands in `capture` the
/// machine's resumable_commands allow to be run again when tmux is brought
/// back.
pub fn tell_saved(path: &str, capture: &Capture, machine: &Machine, printer: &mut Printer) {
    printer.line(&format!("tmux: wrote {path} — {}", capture.counts()));
    let hostname = &machine.hostname;
    let command = match capture.purpose {
        // `reboop bounce` brings tmux back itself, and if it's cut short, its
        // error names `reboop catch`.
        Purpose::Reboot   => None,
        Purpose::Shutdown => Some(format!("`reboop catch {hostname}`")),
        Purpose::TmuxStop => Some(format!("`reboop tmux start {hostname}`")),
        Purpose::Check    => unreachable!("a check's capture isn't saved to be brought back"),
    };
    let resumable = capture.resumable(&machine.resumable_commands);
    match (command, resumable.is_empty()) {
        (None,          true)  => {}
        (Some(command), true)  => printer.line(&format!("tmux: {command} will bring tmux back")),
        (None,          false) => printer.line(&indented_list("tmux: will resume commands:", &resumable)),
        (Some(command), false) => printer.line(&indented_list(&format!("tmux: {command} will resume commands:"), &resumable)),
    }
}

/// The path of a saved capture given as an absolute path, or by its name in
/// [`DIR`].
pub fn saved_path(name_or_path: &str) -> String {
    if name_or_path.starts_with('/') { name_or_path.to_string() } else { format!("{DIR}/{name_or_path}") }
}

/// Reads the capture saved at `path` on the machine.
pub fn load(session: &mut Session, path: &str) -> Result<Capture> {
    let json = session.run_ok(&format!("cat {}", shell_quote(path)), QUICK).with_context(|| format!("failed to read {path}"))?;
    serde_json::from_str(&json).with_context(|| format!("{path} isn't a capture"))
}

/// The capture that [`PENDING`] points to, with its path, if there is one.
pub fn pending(session: &mut Session) -> Result<Option<(String, Capture)>> {
    let output = session.run(&format!("test -L {PENDING} && readlink {PENDING}"), QUICK)?;
    if output.status != 0 {
        return Ok(None);
    }
    let path = saved_path(output.stdout_text().trim_end());
    Ok(Some((path.clone(), load(session, &path)?)))
}

/// Removes [`PENDING`] for good (syncing [`DIR`]), keeping the capture it
/// pointed to.
pub fn forget_pending(session: &mut Session) -> Result<()> {
    session.run_ok(&format!("rm -f {PENDING} && sync {DIR}"), QUICK).map(drop)
}

/// Removes [`PENDING`] if it points to a capture taken for a reboot or
/// shutdown during the boot `boot_id` (see [`Capture::outlived`]): if that's
/// this boot, the reboot or shutdown didn't happen.
pub fn forget_outlived(session: &mut Session, boot_id: &str) -> Result<()> {
    if let Some((_, capture)) = pending(session)?
        && capture.outlived(boot_id)
    {
        forget_pending(session)?;
    }
    Ok(())
}

/// Something about bringing a server back failed on the machine, as opposed
/// to the session failing: a problem to report, not a reason to stop.
#[derive(Debug)]
struct Failed(String);

impl fmt::Display for Failed {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Failed {}

/// Whether `error` is a [`Failed`].
fn is_failure(error: &anyhow::Error) -> bool {
    error.downcast_ref::<Failed>().is_some()
}

/// The start of a shell command line that runs a tmux client against the
/// server at `server`'s socket, as `server`'s user, with `tmux_as`: see
/// [`tmux::CLIENT_FUNCTIONS`], which the script has to start with.  That
/// the client runs without an environment also matters for what it makes: a
/// session would get some of it (like SSH_CONNECTION), and a pane made
/// through a client that isn't attached gets the client's PATH.  (Sessions
/// are made with -E too, since update-environment would take the missing
/// DISPLAY and such as reasons to unset the server's in them.)
fn client(server: &Server) -> String {
    format!("tmux_as {} {}", shell_quote(&server.user), shell_quote(&server.socket))
}

/// Runs `tmux ARGS` against `server` (see [`client`]), returning its
/// output.  A failure of tmux's, or a refusal to run it, is a [`Failed`].
fn run_tmux(session: &mut Session, server: &Server, args: &str) -> Result<String> {
    let output = session.run(&tmux::with_client_functions(&format!("{} {args}", client(server))), QUICK)?;
    if output.status != 0 {
        return Err(Failed(format!("tmux {} failed: {}", args.split_whitespace().next().unwrap_or_default(), output.stderr_text())).into());
    }
    Ok(output.stdout_text())
}

/// `id` if it's a tmux id of the kind that starts with `sigil`, like "@12"
/// for a window ('@') or "%3" for a pane ('%'); else a [`Failed`].  The ids
/// that a server prints go into shell scripts that root runs, and what a
/// server prints is its owner's word: a `command-alias` in the owner's
/// ~/.tmux.conf can put anything in place of a command's output.
fn checked_id(id: &str, sigil: char) -> Result<&str> {
    let digits = id.strip_prefix(sigil).unwrap_or_default();
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(Failed(format!("tmux printed {id:?} where the id of a window or pane (like {sigil}1) was expected")).into());
    }
    Ok(id)
}

/// `value` as a tmux argument that tmux expands as a format, like a `-c`
/// directory or a session or window name, with its "#"s kept.
fn format_quote(value: &str) -> String {
    shell_quote(&value.replace('#', "##"))
}

/// Waits (up to [`MOUNT_TIMEOUT`]) until no `mount` process is running, so
/// that filesystems a script is mounting in parallel are there.  (Just
/// mount itself, which waits for the mount.* helper it runs; some helpers
/// stay around as the filesystem's daemon.)  Returns whether that happened.
fn wait_for_mounts(session: &mut Session, printer: &mut Printer) -> Result<bool> {
    let deadline = Deadline::after(MOUNT_TIMEOUT);
    loop {
        let comms = session.run_ok("ps -e -o comm=", QUICK)?;
        let mounting = comms.lines().filter(|comm| comm.trim() == "mount").count();
        if mounting == 0 {
            return Ok(true);
        }
        if deadline.has_passed() {
            return Ok(false);
        }
        printer.progress(&format!("Waiting for {} to finish before bringing tmux back", count(mounting, "mount process")));
        sleep(MOUNT_INTERVAL);
    }
}

/// Starts `server`'s user's tmux server at its socket, with its first
/// session, `first`, whose first window starts in `cwd`: from a transient
/// unit that logs the user in through PAM, which puts the server in a
/// logind session scope of the user's, as a login would, where it stays
/// once the unit is done, like a tmux left behind by logging out.  The
/// server gets the umask that `server` was captured with, if the capture has
/// it, or else the one that the unit gives it.  Before that, the user makes
/// any directory that's missing on the way to the socket, accessible to the
/// user only.  The server isn't started in a directory where someone else
/// could put another in its place (see `only_theirs` in
/// [`tmux::CLIENT_FUNCTIONS`]), and it's started at the directory's real
/// path, which is the one that was checked.
fn start_server(session: &mut Session, server: &Server, first: &TmuxSession, cwd: &str) -> Result<()> {
    let (socket_dir, socket_name) = server.socket.rsplit_once('/').unwrap_or((".", &server.socket));
    let mut set_umask = String::new();
    if let Some(umask) = &server.umask {
        // It goes into a shell script, and a capture can be edited.
        if !tmux::is_umask(umask) {
            return Err(Failed(format!("the capture has {umask:?} as the server's umask")).into());
        }
        set_umask = format!("umask {umask} && ");
    }
    // The unit's script, whose $1 is the real path of the socket's directory
    let script = format!(
        "{set_umask}exec tmux -S \"$1\"/{} new-session -d -s {} -x {STAGING_SIZE} -y {STAGING_SIZE} -c {}",
        shell_quote(socket_name),
        format_quote(&first.name),
        format_quote(cwd)
    );
    let unit = format!("reboop-tmux-$(systemd-escape -- {})-$(date +%s%N)", shell_quote(&server.user));
    let description = format!("reboop: {}'s tmux server at {}", server.user, server.socket);
    // systemd-run would otherwise expand $VARIABLEs in the command line.
    // The last try says on stderr why the server doesn't answer.
    let start = tmux::with_client_functions(&format!(
        "as_user {user} sh -c {} || exit 1
dir=$(realpath -- {dir}) && uid=$(id -u -- {user}) || exit 1
only_theirs \"$uid\" \"$dir\" || {{ echo \"not starting tmux at \"{socket}\": $why\" >&2; exit 1; }}
unit={unit} && systemd-run --quiet --unit=\"$unit\" --uid={user} -p PAMName=login --expand-environment=no --description={} /bin/sh -c {} sh \"$dir\" || exit 1
i=0; until {has_session} 2>/dev/null; do i=$((i + 1)); [ $i -ge {} ] && {{ {has_session}; systemctl status --no-pager \"$unit\" 2>&1; exit 1; }}; sleep 0.2; done",
        shell_quote(&format!("umask 077 && mkdir -p {}", shell_quote(socket_dir))),
        shell_quote(&description),
        shell_quote(&script),
        SERVER_TIMEOUT.as_millis() / 200,
        user = shell_quote(&server.user),
        dir = shell_quote(socket_dir),
        socket = shell_quote(&server.socket),
        has_session = format!("{} has-session -t {}", client(server), shell_quote(&format!("={}", first.name)))
    ));
    let output = session.run(&start, SERVER_TIMEOUT + QUICK)?;
    if output.status != 0 {
        return Err(Failed(format!("the server didn't start: {}\n{}", output.stderr_text(), output.stdout_text().trim_end())).into());
    }
    Ok(())
}

/// Recreates `window` in the session `name` of `server`: as the window
/// that's already there, `first` (its id, index and first pane's id, as the
/// session was created with it), or as a new one.  Returns its id, and its
/// pane ids, in the panes' order.
fn create_window(session: &mut Session, server: &Server, name: &str, window: &Window, first: Option<(&str, u32, &str)>) -> Result<(String, Vec<String>)> {
    let [first_pane, more @ ..] = &window.panes[..] else { return Err(Failed("the window has no panes".into()).into()) };
    let (window_id, mut pane_ids) = match first {
        Some((id, index, pane_id)) => {
            if index != window.index {
                run_tmux(session, server, &format!("move-window -s {id} -t {}", shell_quote(&format!("={name}:{}", window.index))))?;
            }
            if let Some(window_name) = &window.name {
                run_tmux(session, server, &format!("rename-window -t {id} {}", format_quote(window_name)))?;
            }
            (id.to_string(), vec![pane_id.to_string()])
        }
        None => {
            let named = window.name.as_ref().map_or(String::new(), |window_name| format!(" -n {}", format_quote(window_name)));
            let target = shell_quote(&format!("={name}:{}", window.index));
            let ids = run_tmux(session, server, &format!("new-window -d -t {target} -c {}{named} -P -F '#{{window_id}} #{{pane_id}}'", format_quote(&first_pane.cwd)))?;
            let (window_id, pane_id) = ids.trim_end().split_once(' ').ok_or_else(|| Failed(format!("new-window printed {ids:?}")))?;
            (checked_id(window_id, '@')?.to_string(), vec![checked_id(pane_id, '%')?.to_string()])
        }
    };
    // Each pane after the first is split off below the one before it, at
    // full width and 2 rows, for the layout to size.
    for pane in more {
        let previous = pane_ids.last().unwrap().clone();
        let id = run_tmux(session, server, &format!("split-window -d -f -v -l 2 -t {previous} -c {} -P -F '#{{pane_id}}'", format_quote(&pane.cwd)))?;
        pane_ids.push(checked_id(id.trim_end(), '%')?.to_string());
    }
    run_tmux(session, server, &format!("select-layout -t {window_id} {}", shell_quote(&window.layout)))?;
    if let Some(active) = window.panes.iter().position(|pane| pane.active) {
        run_tmux(session, server, &format!("select-pane -t {}", pane_ids[active]))?;
    }
    if window.active {
        run_tmux(session, server, &format!("select-window -t {window_id}"))?;
    }
    Ok((window_id, pane_ids))
}

/// Links the window with id `linked`, which was made for another session,
/// into the session `name` of `server` as `window`, in place of `first` (the
/// window that the session was created with, and its index), if given.
fn link_window(session: &mut Session, server: &Server, name: &str, window: &Window, linked: &str, first: Option<(&str, u32)>) -> Result<()> {
    let target = shell_quote(&format!("={name}:{}", window.index));
    // -k: in place of the first window, if that's at the index
    run_tmux(session, server, &format!("link-window -d -k -s {linked} -t {target}"))?;
    if let Some((id, index)) = first
        && index != window.index
    {
        run_tmux(session, server, &format!("kill-window -t {id}"))?;
    }
    if window.active {
        run_tmux(session, server, &format!("select-window -t {target}"))?;
    }
    Ok(())
}

/// Why a pane isn't as it should be.
enum NotReady {
    /// It's gone already, as when its shell exited at once.
    Gone,
    /// Its shell didn't reach its prompt within [`PROMPT_TIMEOUT`].
    NoPrompt,
    /// Its process is in this directory, not the pane's.
    Elsewhere(String),
    /// The pane's directory is on the filesystem mounted here, not where it
    /// was.
    OtherMount(String),
    /// Checking on it went wrong like this.
    Unchecked(String),
}

/// Checks that the process in pane `pane_id` of `server` is in `pane`'s
/// directory (by its real path, as the pane's may go through a symlink), and
/// that the directory is on the filesystem mounted where it was.  If
/// `prompt`, first waits (up to [`PROMPT_TIMEOUT`]) for the pane's shell to
/// be at its prompt: in the foreground (its own process group, not a
/// child's, is the terminal's foreground one), reading in non-canonical
/// mode, as a line editor does.  The pane's pid and terminal are the
/// server's word, so the pid has to be a number, and the terminal is opened
/// as `server`'s user (with `as_user` of [`tmux::CLIENT_FUNCTIONS`]).
fn check_pane(session: &mut Session, server: &Server, pane_id: &str, pane: &Pane, prompt: bool) -> Result<Result<(), NotReady>> {
    let script = format!(
        r#"set -- $({client} display -p -t {pane_id} -F '#{{pane_pid}} #{{pane_tty}}' 2>/dev/null)
pid=$1 tty=$2
[ -n "$tty" ] || exit 1
case $pid in *[!0-9]*) echo "tmux printed an unexpected pane_pid" >&2; exit 5;; esac
if [ {} = 1 ]; then
    i=0
    until [ "$(ps -o tpgid= -p $pid | tr -d ' ')" = "$pid" ] && as_user {user} stty -F "$tty" -a 2>/dev/null | grep -q -- '-icanon'; do
        [ -d /proc/$pid ] || exit 1
        i=$((i + 1)); [ $i -ge {} ] && exit 2; sleep 0.1
    done
fi
cwd=$(readlink /proc/$pid/cwd) || cwd=
[ "$cwd" = "$(readlink -f -- {cwd})" ] || {{ printf '%s' "$cwd"; exit 3; }}
m=$(findmnt -T {cwd} -n -o TARGET 2>/dev/null | head -n1)
[ "$m" = {} ] || {{ printf '%s' "$m"; exit 4; }}"#,
        u8::from(prompt),
        PROMPT_TIMEOUT.as_millis() / 100,
        shell_quote(&pane.mountpoint),
        client = client(server),
        user = shell_quote(&server.user),
        cwd = shell_quote(&pane.cwd)
    );
    let output = session.run(&tmux::with_client_functions(&script), PROMPT_TIMEOUT + QUICK)?;
    Ok(match output.status {
        0 => Ok(()),
        1 => Err(NotReady::Gone),
        2 => Err(NotReady::NoPrompt),
        3 => Err(NotReady::Elsewhere(output.stdout_text())),
        4 => Err(NotReady::OtherMount(output.stdout_text())),
        status => Err(NotReady::Unchecked(format!("checking on it exited with status {status}: {}", output.stderr_text()))),
    })
}

/// Checks the panes of `window` (which has pane ids `pane_ids`) in session
/// `name` of `server`, which is being brought back, and runs their commands
/// again in them where `patterns` allow, telling the user.  Returns the
/// problems: panes that aren't where they should be, and commands that
/// couldn't be run.
fn restore_panes(session: &mut Session, server: &Server, patterns: &CommandPatterns, name: &str, window: &Window, pane_ids: &[String], printer: &mut Printer) -> Result<Vec<String>> {
    let mut problems = Vec::new();
    for (pane, pane_id) in window.panes.iter().zip(pane_ids) {
        let verdict = tmux::verdict(pane, patterns);
        let place = format!("{} in {}", location(name, window.index, pane.index), pane.cwd);
        let where_ = format!("{}'s {place}", server.user);
        let command = match &verdict {
            Verdict::Resume(command) => Some(command.clone()),
            Verdict::Idle | Verdict::Block(_) => None,
        };
        let problem = |why: String| match &command {
            Some(command) => format!("{where_}: {command} wasn't run again: {why}"),
            None => format!("{where_}: {why}"),
        };
        let typed = matches!(pane.running, Running::Typed { .. });
        if let Err(not_ready) = check_pane(session, server, pane_id, pane, command.is_some() && typed)? {
            problems.push(problem(match not_ready {
                NotReady::Gone => "the pane was gone right after it was made".into(),
                NotReady::NoPrompt => format!("its shell didn't reach its prompt within {}s", PROMPT_TIMEOUT.as_secs()),
                NotReady::Elsewhere(cwd) => format!("its shell is in {cwd:?} (does {} exist?)", pane.cwd),
                NotReady::OtherMount(mountpoint) => format!("{} is on the filesystem mounted at {mountpoint:?}, not {:?} as before", pane.cwd, pane.mountpoint),
                NotReady::Unchecked(why) => why,
            }));
            continue;
        }
        let Some(command) = &command else {
            if let Verdict::Block(why) = verdict {
                printer.line(&format!("tmux: {}: left {place} idle: {why}", server.user));
            }
            continue;
        };
        let client = client(server);
        let run = match &pane.running {
            // Pasted as typed (with bracketed paste, so a line break doesn't
            // run what's before it), then Enter
            Running::Typed { command } => format!(
                "{client} set-buffer -b {BUFFER} -- {} && {client} paste-buffer -p -d -b {BUFFER} -t {pane_id} && {client} send-keys -t {pane_id} Enter",
                shell_quote(command)
            ),
            // Through tmux's own parser, which takes the quoting back
            Running::Started { command } => format!("printf '%s\\n' {} | {client} source-file -", shell_quote(&format!("respawn-pane -k -t {pane_id} {command}"))),
            _ => unreachable!("only typed and started commands are resumable"),
        };
        let output = session.run(&tmux::with_client_functions(&run), QUICK)?;
        if output.status == 0 {
            printer.line(&format!("tmux: {}: resumed {place}: {command}", server.user));
        } else {
            problems.push(problem(format!("tmux failed: {}", output.stderr_text())));
        }
    }
    Ok(problems)
}

/// Brings back `server`'s sessions (into the server at its socket if one's
/// running, else into one started for it), running their commands again
/// where `patterns` allow, telling the user, and adding the problems to
/// `problems`: those found before a failure that ends the server's restore
/// too.
fn restore_server(session: &mut Session, server: &Server, patterns: &CommandPatterns, problems: &mut Vec<String>, printer: &mut Printer) -> Result<()> {
    let socket = &server.socket;
    // The sessions already there, if a server's running at the socket: tmux
    // fails with status 1 if none answers there.  A socket that isn't safe
    // to connect to isn't a place to start a server.
    let listed = session.run(&tmux::with_client_functions(&format!("{} list-sessions -F '#{{session_name}}'", client(server))), QUICK)?;
    let mut existing = None;
    if listed.status == 0 {
        existing = Some(listed.stdout_text().lines().map(String::from).collect::<Vec<_>>());
    } else if !matches!(listed.status, 1 | tmux::NO_SOCKET) {
        return Err(Failed(format!("tmux list-sessions failed (status {}): {}", listed.status, listed.stderr_text().trim_end())).into());
    }
    let verb = if existing.is_some() { "adding to" } else { "creating" };
    printer.line(&format!("tmux: {}: {verb} {socket}: {}", server.user, server.counts()));
    // The session of each session group whose windows the group's others
    // are to share: one that's there already, or else the first brought back
    let mut groups: HashMap<&str, &str> = HashMap::new();
    for tmux_session in &server.sessions {
        if let Some(group) = &tmux_session.group
            && existing.as_ref().is_some_and(|names| names.contains(&tmux_session.name))
        {
            groups.entry(group).or_insert(&tmux_session.name);
        }
    }
    // The id of the window that each captured one became, by its first
    // pane's id, for linking a window that was in several sessions into each
    let mut made: HashMap<&str, String> = HashMap::new();
    for tmux_session in &server.sessions {
        let name = &tmux_session.name;
        let not_recreated = |error: &anyhow::Error| format!("{}'s session {name} couldn't be recreated: {error:#}", server.user);
        if existing.as_ref().is_some_and(|names| names.contains(name)) {
            problems.push(format!("{}'s tmux at {socket} already has a session called {name}, which was left alone", server.user));
            continue;
        }
        let Some(first_window) = tmux_session.windows.first() else {
            problems.push(not_recreated(&anyhow!("it has no windows")));
            continue;
        };
        let Some(first_pane) = first_window.panes.first() else {
            problems.push(not_recreated(&anyhow!("its window {} has no panes", first_window.index)));
            continue;
        };
        if let Some(first) = tmux_session.group.as_deref().and_then(|group| groups.get(group)) {
            // The group's windows are shared, but each session has its own
            // active one.
            let active = tmux_session.windows.iter().find(|window| window.active);
            let select = active.map_or(String::new(), |window| format!(" \\; select-window -t {}", shell_quote(&format!("={name}:{}", window.index))));
            let joined = format!("new-session -d -E -s {} -t {} -c {}{select}", format_quote(name), shell_quote(&format!("={first}")), format_quote(&first_pane.cwd));
            match run_tmux(session, server, &joined) {
                Ok(_) => existing.get_or_insert_with(Vec::new).push(name.clone()),
                Err(error) if is_failure(&error) => problems.push(not_recreated(&error)),
                Err(error) => return Err(error),
            }
            continue;
        }
        let created = match &existing {
            // A server that doesn't start fails the whole server's restore,
            // rather than being tried again for each session.
            None => {
                start_server(session, server, tmux_session, &first_pane.cwd)?;
                run_tmux(session, server, &format!("display -p -t {} -F '#{{window_id}} #{{window_index}} #{{pane_id}}'", shell_quote(&format!("={name}:^"))))
            }
            Some(_) => run_tmux(
                session,
                server,
                &format!("new-session -d -E -s {} -x {STAGING_SIZE} -y {STAGING_SIZE} -c {} -P -F '#{{window_id}} #{{window_index}} #{{pane_id}}'", format_quote(name), format_quote(&first_pane.cwd)),
            ),
        };
        let created = match created {
            Ok(created) => created,
            Err(error) if is_failure(&error) => {
                problems.push(not_recreated(&error));
                continue;
            }
            Err(error) => return Err(error),
        };
        existing.get_or_insert_with(Vec::new).push(name.clone());
        if let Some(group) = &tmux_session.group {
            groups.insert(group, name);
        }
        let unexpected = || Failed(format!("unexpected tmux output {created:?}"));
        let [window_id, index, pane_id] = created.split_whitespace().collect::<Vec<_>>()[..] else { return Err(unexpected().into()) };
        let index: u32 = index.parse().map_err(|_| unexpected())?;
        let window_id = checked_id(window_id, '@')?;
        let pane_id = checked_id(pane_id, '%')?;
        for (i, window) in tmux_session.windows.iter().enumerate() {
            let window_not_recreated = |error: &anyhow::Error| format!("{}'s {name}:{} couldn't be recreated: {error:#}", server.user, window.index);
            let first_pane_id = window.panes.first().map_or("", |pane| pane.id.as_str());
            if let Some(linked) = made.get(first_pane_id) {
                match link_window(session, server, name, window, linked, (i == 0).then_some((window_id, index))) {
                    Ok(()) => {}
                    Err(error) if is_failure(&error) => problems.push(window_not_recreated(&error)),
                    Err(error) => return Err(error),
                }
                continue;
            }
            let first = (i == 0).then_some((window_id, index, pane_id));
            let (new_id, pane_ids) = match create_window(session, server, name, window, first) {
                Ok(made) => made,
                Err(error) if is_failure(&error) => {
                    problems.push(window_not_recreated(&error));
                    continue;
                }
                Err(error) => return Err(error),
            };
            made.insert(first_pane_id, new_id);
            problems.extend(restore_panes(session, server, patterns, name, window, &pane_ids, printer)?);
        }
    }
    Ok(())
}

/// Brings back what `capture` describes, running the commands that
/// `patterns` allow again, once mounts in progress are done, telling the
/// user.  Returns the problems (none if all is well).
pub fn restore(session: &mut Session, capture: &Capture, patterns: &CommandPatterns, printer: &mut Printer) -> Result<Vec<String>> {
    let mut problems = Vec::new();
    if capture.servers.is_empty() {
        printer.line("tmux: no servers to bring back");
        return Ok(problems);
    }
    if !wait_for_mounts(session, printer)? {
        let problem = format!("mount processes were still running after {}s; bringing tmux back anyway", MOUNT_TIMEOUT.as_secs());
        printer.styled_line(Red, &problem);
        problems.push(problem);
    }
    for server in &capture.servers {
        if let Some(error) = &server.error {
            problems.push(format!("{} couldn't be listed when captured ({error}), so there's nothing to bring back", server.name()));
            continue;
        }
        match restore_server(session, server, patterns, &mut problems, printer) {
            Ok(()) => {}
            Err(error) if is_failure(&error) => {
                let problem = format!("{} couldn't be brought back: {error:#}", server.name());
                printer.styled_line(Red, &problem);
                problems.push(problem);
            }
            Err(error) => return Err(error),
        }
    }
    Ok(problems)
}

/// Brings back what the capture pending on the machine (see [`PENDING`])
/// describes, if one is: see [`restore`], which `machine`'s
/// resumable_commands are for.  Fails if the capture was taken for a
/// reboot or shutdown during this very boot, so that the machine didn't go
/// down after all, or if it can't be read.  Either way, the capture is no
/// longer pending.  Returns the problems, or `None` if nothing is pending.
pub fn restore_pending(session: &mut Session, machine: &Machine, printer: &mut Printer) -> Result<Option<Vec<String>>> {
    let pending = pending(session);
    // First, so that a restore that's cut short isn't repeated on top of
    // itself; the capture stays in DIR for `reboop tmux start --saved`.
    if !matches!(pending, Ok(None)) {
        forget_pending(session)?;
    }
    let Some((path, capture)) = pending? else { return Ok(None) };
    if capture.outlived(&facts::boot_id(session)?) {
        bail!("{path} was taken for a reboot or shutdown during this boot, which didn't happen; not bringing it back");
    }
    printer.line(&format!("tmux: read {path}"));
    Ok(Some(restore(session, &capture, &machine.resumable_commands, printer)?))
}

/// Kills every server in `capture`, waiting for each to exit.  (That hangs
/// up on the panes' processes, as closing a terminal does; one that ignores
/// SIGHUP keeps running.)
fn stop_servers(session: &mut Session, capture: &Capture, printer: &mut Printer) -> Result<()> {
    for server in &capture.servers {
        let script = format!(
            "{} kill-server; i=0; while [ -d /proc/{} ]; do i=$((i + 1)); [ $i -ge {} ] && exit 1; sleep 0.1; done",
            client(server),
            server.pid,
            STOP_TIMEOUT.as_millis() / 100
        );
        let output = session.run(&tmux::with_client_functions(&script), STOP_TIMEOUT + QUICK)?;
        if output.status != 0 {
            // What kept kill-server from being sent, if anything did
            let said = output.stderr_text();
            let why = if said.trim().is_empty() { String::new() } else { format!(": {}", said.trim()) };
            bail!("{} (pid {}) didn't exit within {}s{why}", server.name(), server.pid, STOP_TIMEOUT.as_secs());
        }
        printer.line(&format!("tmux: {}: stopped {}", server.user, server.socket));
    }
    Ok(())
}

/// Opens a session to `machine`, making sure it's the machine.
fn open(ssh: &Ssh, machine: &Machine) -> Result<Session> {
    let mut session = Session::open(ssh, &machine.target(), OPEN_TIMEOUT)?;
    facts::ensure_hostname(&mut session, &machine.hostname)?;
    Ok(session)
}

/// Lists what's in `machine`'s tmux servers (or in the capture `saved` on
/// it, if given: see [`saved_path`]), telling the user: see
/// [`tmux::listing`].  A look at the servers is saved on the machine.
pub fn list(ssh: &Ssh, machine: &Machine, saved: Option<&str>, printer: &mut Printer) -> Result<()> {
    let mut session = open(ssh, machine)?;
    let capture = match saved {
        Some(saved) => {
            let path = saved_path(saved);
            let capture = load(&mut session, &path)?;
            printer.line(&format!("{path}, saved at {} for a {}, has {}:", capture.captured_at.strftime("%Y-%m-%d %H:%M:%S UTC"), capture.purpose, capture.counts()));
            capture
        }
        None => {
            let capture = Capture::new(Purpose::Check, &facts::boot_id(&mut session)?, tmux::capture(&mut session)?);
            save(&mut session, &capture, false)?;
            if capture.servers.is_empty() {
                printer.line(&format!("{} has no tmux servers", machine.hostname));
            }
            capture
        }
    };
    for text in tmux::listing(&capture.servers, machine.tmux, &machine.resumable_commands, printer.color) {
        printer.line(&text);
    }
    Ok(())
}

/// Stops `machine`'s tmux servers if every pane's command is resumable (by
/// its resumable_commands, whatever its tmux setting) and every server
/// could be listed, saving what's in them first for `start` to bring back,
/// telling the user.  Returns the reasons not to, if it wasn't okay (none if
/// the servers were stopped).
pub fn stop(ssh: &Ssh, machine: &Machine, printer: &mut Printer) -> Result<Vec<String>> {
    let hostname = &machine.hostname;
    let mut session = open(ssh, machine)?;
    let capture = Capture::new(Purpose::TmuxStop, &facts::boot_id(&mut session)?, tmux::capture(&mut session)?);
    let blockers = tmux::blockers(TmuxPolicy::Resume, &machine.resumable_commands, &capture.servers);
    if !blockers.is_empty() {
        printer.styled_line(Red, &indented_list(&format!("Not stopping tmux on {hostname}:"), &blockers));
        return Ok(blockers);
    }
    if capture.servers.is_empty() {
        printer.line(&format!("{hostname} has no tmux servers to stop"));
        return Ok(vec![]);
    }
    let path = save(&mut session, &capture, true)?;
    tell_saved(&path, &capture, machine, printer);
    stop_servers(&mut session, &capture, printer)?;
    Ok(vec![])
}

/// Brings back what's pending on `machine` (see [`restore_pending`]), or the
/// capture `saved` on it if given (see [`saved_path`]), telling the user.
/// Returns the problems.  Fails if nothing is brought back for want of a
/// capture.
pub fn start(ssh: &Ssh, machine: &Machine, saved: Option<&str>, printer: &mut Printer) -> Result<Vec<String>> {
    let hostname = &machine.hostname;
    let mut session = open(ssh, machine)?;
    let problems = match saved {
        Some(saved) => {
            let path = saved_path(saved);
            let capture = load(&mut session, &path)?;
            printer.line(&format!("tmux: read {path}"));
            restore(&mut session, &capture, &machine.resumable_commands, printer)?
        }
        None => restore_pending(&mut session, machine, printer)?
            .ok_or_else(|| anyhow!("nothing is pending on {hostname} to bring back; `reboop tmux start {hostname} --saved FILE` brings back one of the captures in {DIR}"))?,
    };
    if problems.is_empty() {
        printer.line(&format!("tmux is back on {hostname}, and all is well"));
    } else {
        printer.styled_line(Red, &indented_list(&format!("tmux is back on {hostname}, but:"), &problems));
    }
    Ok(problems)
}

/// Runs `command` on the configured machine `hostname`, in color if `color`.
fn with_machine<T>(hostname: &str, color: bool, command: impl FnOnce(&Ssh, &Machine, &mut Printer) -> Result<T>) -> Result<T> {
    let machines = config::load(&config::config_dir()?)?;
    let machine = config::find(&machines, hostname)?;
    Printer::with_stdout(color, |printer| command(&Ssh::default(), machine, printer))
}

/// `reboop tmux list`: see [`list`].  Returns the exit status: 0.
pub fn run_list(hostname: &str, saved: Option<&str>, color: bool) -> Result<u8> {
    with_machine(hostname, color, |ssh, machine, printer| list(ssh, machine, saved, printer))?;
    Ok(0)
}

/// `reboop tmux stop`: see [`stop`].  Returns the exit status: 0 if the
/// servers were stopped, or 2 if it wasn't okay to.
pub fn run_stop(hostname: &str, color: bool) -> Result<u8> {
    let blockers = with_machine(hostname, color, stop)?;
    Ok(if blockers.is_empty() { 0 } else { 2 })
}

/// `reboop tmux start`: see [`start`].  Returns the exit status: 0 if all is
/// well, or 1 if there were problems.
pub fn run_start(hostname: &str, saved: Option<&str>, color: bool) -> Result<u8> {
    let problems = with_machine(hostname, color, |ssh, machine, printer| start(ssh, machine, saved, printer))?;
    Ok(if problems.is_empty() { 0 } else { 1 })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preflight::test_machine;
    use crate::printer::printed;
    use crate::tmux::tests::{patterns, test_server};

    #[test]
    fn names_files_by_time_and_purpose() {
        let mut capture = Capture::new(Purpose::Reboot, "4f6f3fbb", vec![]);
        capture.captured_at = "2026-11-07T06:32:28.5126Z".parse().unwrap();
        assert_eq!(capture.file_name(), "20261107T063228.512Z.reboot.json");
        capture.purpose = Purpose::TmuxStop;
        assert_eq!(capture.file_name(), "20261107T063228.512Z.tmux-stop.json");
        assert_eq!(saved_path("20261107T063228.512Z.check.json"), "/var/lib/reboop/tmux/20261107T063228.512Z.check.json");
        assert_eq!(saved_path("/tmp/x.json"), "/tmp/x.json");
    }

    #[test]
    fn tells_whether_a_reboot_or_shutdown_happened_after_a_capture() {
        assert!(Capture::new(Purpose::Reboot, "4f6f3fbb", vec![]).outlived("4f6f3fbb"));
        assert!(Capture::new(Purpose::Shutdown, "4f6f3fbb", vec![]).outlived("4f6f3fbb"));
        assert!(!Capture::new(Purpose::Reboot, "4f6f3fbb", vec![]).outlived("9d1c2e07"));
        // `reboop tmux stop` and checks don't take the machine down
        assert!(!Capture::new(Purpose::TmuxStop, "4f6f3fbb", vec![]).outlived("4f6f3fbb"));
        assert!(!Capture::new(Purpose::Check, "4f6f3fbb", vec![]).outlived("4f6f3fbb"));
    }

    #[test]
    fn captures_round_trip_as_json() {
        let capture = Capture::new(Purpose::Shutdown, "4f6f3fbb", vec![test_server()]);
        let json = serde_json::to_string_pretty(&capture).unwrap();
        assert!(json.contains("\"purpose\": \"shutdown\""), "{json}");
        assert_eq!(serde_json::from_str::<Capture>(&json).unwrap(), capture);
        assert_eq!(capture.counts(), "1 tmux server with 1 session and 3 panes");
        assert_eq!(Capture::new(Purpose::Check, "x", vec![]).counts(), "no tmux servers");
        let resumable = ["at's work:0.1 in /data: rsync -a /data/ /backup/", "at's work:3.0 in /home/at: htop"];
        assert_eq!(capture.resumable(&patterns(&["rsync .*", "htop"])), resumable);
        // A window linked into a second session is in it too, but runs once.
        let mut linked = capture.clone();
        let mut other = linked.servers[0].sessions[0].clone();
        other.name = "other".into();
        other.windows.retain(|window| window.index == 3);
        linked.servers[0].sessions.push(other);
        assert_eq!(linked.resumable(&patterns(&["rsync .*", "htop"])), resumable);
    }

    #[test]
    fn names_the_command_that_brings_a_capture_back() {
        let told = |machine: &Machine, purpose| {
            printed(false, None, None, |printer| tell_saved("/x.json", &Capture::new(purpose, "4f6f3fbb", vec![test_server()]), machine, printer))
        };
        let machine = Machine { resumable_commands: patterns(&["htop"]), ..test_machine() };
        let wrote = "tmux: wrote /x.json — 1 tmux server with 1 session and 3 panes\n";
        let htop = ":\n    at's work:3.0 in /home/at: htop\n";
        assert_eq!(told(&machine, Purpose::Reboot),   format!("{wrote}tmux: will resume commands{htop}"));
        assert_eq!(told(&machine, Purpose::Shutdown), format!("{wrote}tmux: `reboop catch one` will resume commands{htop}"));
        assert_eq!(told(&machine, Purpose::TmuxStop), format!("{wrote}tmux: `reboop tmux start one` will resume commands{htop}"));
        // With no command to run again, only the reboop command that brings
        // tmux back is named, if there is one.
        assert_eq!(told(&test_machine(), Purpose::Reboot),   wrote);
        assert_eq!(told(&test_machine(), Purpose::Shutdown), format!("{wrote}tmux: `reboop catch one` will bring tmux back\n"));
        assert_eq!(told(&test_machine(), Purpose::TmuxStop), format!("{wrote}tmux: `reboop tmux start one` will bring tmux back\n"));
    }

    #[test]
    fn checks_ids() {
        assert_eq!(checked_id("@12", '@').unwrap(), "@12");
        assert_eq!(checked_id("%0", '%').unwrap(), "%0");
        for id in ["", "%", "12", "@1", "%1;reboot", "%1 ", "%$(reboot)", "%-1"] {
            assert!(is_failure(&checked_id(id, '%').unwrap_err()), "{id:?}");
        }
    }

    #[test]
    fn quotes_formats() {
        assert_eq!(format_quote("/a/b#c"), "'/a/b##c'");
        assert_eq!(format_quote("it's"), r"'it'\''s'");
    }
}
