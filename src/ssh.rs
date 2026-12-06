//! Logging in as root to machines whose host keys are already known, with
//! the ssh binary (so the user's ssh config, agent and known_hosts all
//! apply), and running commands there.

use crate::child::{self, ChildProcess, Killer};
use crate::deadline::{Deadline, Permanent, retry};
use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use std::fmt;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

/// A timeout for commands that should finish right away.
pub const QUICK: Duration = Duration::from_secs(30);

/// How long to let [`Session::open`] take, which is long enough to
/// authenticate with a key that needs a touch.
pub const OPEN_TIMEOUT: Duration = Duration::from_secs(60);

/// Quotes `s` as a single word for sh(1).
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// A remote command that has /bin/sh run `script`.  Base64 keeps the script
/// intact through root's login shell, whatever that is.
pub fn sh_c(script: &str) -> String {
    format!(r#"exec /bin/sh -c "$(printf %s '{}' | base64 -d)""#, BASE64.encode(script))
}

/// Whether ssh's `stderr` shows a failure that trying again won't fix: the
/// server's host key isn't the known one.  (Not "Permission denied", which
/// can also mean the user missed touching their key.)
pub fn is_permanent_failure(stderr: &str) -> bool {
    ["Host key verification failed", "REMOTE HOST IDENTIFICATION HAS CHANGED"]
        .iter()
        .any(|message| stderr.contains(message))
}

/// Whether ssh's `stderr` shows that it found no SSH server to talk to: the
/// connection was refused, timed out, or had no route, or whatever answered
/// closed the connection before any SSH greeting.  (Not "Permission
/// denied", which a server says, and not the client's own network being
/// unreachable.)
pub fn is_unreachable(stderr: &str) -> bool {
    ["Connection refused", "Connection timed out", "No route to host", "kex_exchange_identification:"]
        .iter()
        .any(|message| stderr.contains(message))
}

/// An SSH server to log in to as root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    /// What ssh calls the machine, which picks the `Host` stanzas of the
    /// user's ssh config that apply.
    pub name: String,
    /// Where to connect, whatever the ssh config says.  known_hosts entries
    /// are looked up by this, as when a `Host` stanza sets HostName.
    pub address: String,
    pub port: u16,
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "root@{} ({}) port {}", self.name, self.address, self.port)
    }
}

/// How to run ssh(1).
#[derive(Clone, Debug, Default)]
pub struct Ssh {
    /// Arguments for every ssh invocation, placed before the destination;
    /// e.g. `-F some_config`.
    pub extra_args: Vec<String>,
}

impl Ssh {
    /// An ssh command that logs in to `target` and has root's login shell
    /// run `remote_command`, with extra ssh `options`.
    ///
    /// The options set here come first, so they outrank `options`,
    /// `extra_args` and the user's ssh config (ssh takes an option's first
    /// value).  Keepalives notice a network that disappeared without closing
    /// the connection (as when an initrd switches root), ControlPath=none
    /// keeps a ControlMaster from reusing a connection that died with the
    /// previous boot, and StrictHostKeyChecking=yes (even where the config
    /// says accept-new) refuses a host whose key isn't already known, rather
    /// than saving its key for later logins, perhaps sending a secret, to
    /// trust.
    pub fn command(&self, target: &Target, options: &[&str], remote_command: &str) -> Command {
        let mut command = Command::new("ssh");
        for option in ["BatchMode=yes", "StrictHostKeyChecking=yes", "ConnectTimeout=15", "ServerAliveInterval=5", "ServerAliveCountMax=3", "ControlPath=none"] {
            command.args(["-o", option]);
        }
        command
            .args(options)
            .args(&self.extra_args)
            .args(["-o", &format!("HostName={}", target.address)])
            .args(["-p", &target.port.to_string()])
            .arg(format!("root@{}", target.name))
            .arg("--")
            .arg(remote_command);
        command
    }

    /// The host keys that known_hosts files have for `target`, looked up as
    /// ssh would look them up (see [`KnownKeys`]), given `extra_args` and
    /// the user's ssh config.  (Not those a KnownHostsCommand would add.)
    pub fn known_keys(&self, target: &Target) -> Result<KnownKeys> {
        let output = child::run(self.command(target, &["-G"], "true"), b"", Deadline::after(QUICK))?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        ensure!(output.status.success(), "`ssh -G` for {target} failed ({}): {}", output.status, stderr.trim());
        let (name, files) = host_key_lookup(&String::from_utf8_lossy(&output.stdout))?;
        let mut known = KnownKeys { name, ..KnownKeys::default() };
        // ssh takes "none" to mean no file.
        for file in files.iter().filter(|file| *file != "none" && Path::new(file).exists()) {
            let mut command = Command::new("ssh-keygen");
            command.args(["-F", &known.name, "-f", file]);
            let output = child::run(command, b"", Deadline::after(QUICK))?;
            match output.status.code() {
                Some(0) => add_found_keys(&mut known, &String::from_utf8_lossy(&output.stdout))?,
                // Not found
                Some(1) => {}
                _ => bail!(
                    "`ssh-keygen -F {} -f {file}` failed ({}): {}",
                    known.name,
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
            }
        }
        Ok(known)
    }
}

/// A public key, as ssh writes one: its type (e.g. "ssh-ed25519") and the
/// key itself in base64.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicKey {
    pub kind: String,
    pub base64: String,
}

impl PublicKey {
    /// Parses `text` as ssh-keygen prints a public key: "TYPE BASE64",
    /// perhaps followed by a comment.
    pub fn parse(text: &str) -> Result<PublicKey> {
        let words: Vec<&str> = text.split_whitespace().collect();
        let [kind, base64, ..] = words[..] else { bail!("malformed public key: {text:?}") };
        Ok(PublicKey { kind: kind.into(), base64: base64.into() })
    }
}

impl fmt::Display for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{} {}", self.kind, self.base64)
    }
}

/// The host keys that ssh's known_hosts files have for a [`Target`].
/// (Certificate authorities don't count.)
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KnownKeys {
    /// What ssh looks the target up by: its HostKeyAlias, or else its
    /// address, as `[ADDRESS]:PORT` unless the port is 22.
    pub name: String,
    /// The keys ssh accepts from the target.
    pub accepted: Vec<PublicKey>,
    /// The keys ssh refuses (@revoked).
    pub revoked: Vec<PublicKey>,
}

/// Where ssh looks for a target's host keys, given the configuration that
/// `ssh -G` printed for the target (`config`).  Returns the name to look
/// up (see [`KnownKeys::name`]) and the known_hosts files, which may not
/// exist.
fn host_key_lookup(config: &str) -> Result<(String, Vec<String>)> {
    let mut hostname = None;
    let mut port = None;
    let mut alias = None;
    let mut files = Vec::new();
    for line in config.lines() {
        let Some((keyword, value)) = line.split_once(' ') else { continue };
        match keyword {
            "hostname"     => hostname = Some(value),
            "port"         => port = Some(value),
            "hostkeyalias" => alias = Some(value),
            "userknownhostsfile" | "globalknownhostsfile" => files.extend(value.split(' ').map(str::to_string)),
            _ => {}
        }
    }
    let (Some(hostname), Some(port)) = (hostname, port) else { bail!("`ssh -G` didn't print the hostname and port: {config:?}") };
    let name = match (alias, port) {
        (Some(alias), _) => alias.to_string(),
        (None, "22") => hostname.to_string(),
        (None, port) => format!("[{hostname}]:{port}"),
    };
    Ok((name, files))
}

/// Adds the keys in `found`, which `ssh-keygen -F` printed, to `known`.
fn add_found_keys(known: &mut KnownKeys, found: &str) -> Result<()> {
    for line in found.lines().filter(|line| !line.trim().is_empty() && !line.starts_with('#')) {
        let words: Vec<&str> = line.split_whitespace().collect();
        let key = |kind: &str, base64: &str| PublicKey { kind: kind.into(), base64: base64.into() };
        match words[..] {
            ["@revoked", _, kind, base64, ..] => known.revoked.push(key(kind, base64)),
            // @cert-authority
            [marker, ..] if marker.starts_with('@') => {}
            [_, kind, base64, ..] => known.accepted.push(key(kind, base64)),
            _ => bail!("unexpected line from `ssh-keygen -F`: {line:?}"),
        }
    }
    Ok(())
}

/// What a command run in a [`Session`] did.
#[derive(Clone, Debug)]
pub struct CommandOutput {
    /// The exit status, or 128 + the signal number if a signal killed it.
    pub status: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl CommandOutput {
    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr).trim_end().to_string()
    }
}

/// Line printed by [`SESSION_SHELL`] once it's ready for commands.
const SESSION_READY: &[u8] = b"reboop-session-ready";

/// The remote end of a [`Session`], run by /bin/sh.  It reads one command per
/// line, base64-encoded, runs it with /bin/sh (stdin from /dev/null so it
/// can't eat the commands that follow), and answers with a line of
/// "STATUS BASE64_STDOUT BASE64_STDERR".  Each command gets its own output
/// files, since a background process it leaves behind may write to them
/// later.
const SESSION_SHELL: &str = r#"
t=$(mktemp -d) || exit 1
trap 'rm -rf "$t"' EXIT
# Exit through the EXIT trap even when a signal ends us, e.g. SIGPIPE when a
# command outlives the connection.
trap 'exit 1' HUP PIPE TERM
echo reboop-session-ready
n=0
while IFS= read -r c; do
    n=$((n + 1))
    printf %s "$c" | base64 -d >"$t/$n.sh" || exit 1
    /bin/sh "$t/$n.sh" </dev/null >"$t/$n.out" 2>"$t/$n.err"
    s=$?
    printf '%s %s %s\n' "$s" "$(base64 -w0 <"$t/$n.out")" "$(base64 -w0 <"$t/$n.err")"
    rm -f "$t/$n.sh" "$t/$n.out" "$t/$n.err"
done
"#;

/// Parses a line of [`SESSION_SHELL`]'s output about a command.
fn parse_response(line: &[u8]) -> Result<CommandOutput> {
    let text = std::str::from_utf8(line)?;
    let [status, stdout, stderr] = text.split(' ').collect::<Vec<_>>()[..] else {
        bail!("malformed response from the remote shell: {text:?}");
    };
    Ok(CommandOutput {
        status: status.parse().with_context(|| format!("malformed status in {text:?}"))?,
        stdout: BASE64.decode(stdout)?,
        stderr: BASE64.decode(stderr)?,
    })
}

/// A root shell on a remote machine that runs commands one at a time over a
/// single SSH connection.  (Some users' keys need a touch per connection.)
///
/// Commands are sh(1) scripts that don't depend on root's login shell.  A
/// command that times out breaks the session, since it may still be running.
pub struct Session {
    ssh: ChildProcess,
    target: Target,
    /// Output received but not yet consumed as lines.
    pending: Vec<u8>,
    /// How much of `pending` is known to have no newline.
    scanned: usize,
    broken: bool,
}

impl Session {
    /// Returns the next line of output without its newline, or `None` if ssh
    /// closed its stdout.
    fn read_line(&mut self, deadline: Deadline) -> Result<Option<Vec<u8>>> {
        loop {
            if let Some(offset) = self.pending[self.scanned..].iter().position(|&b| b == b'\n') {
                let mut line: Vec<u8> = self.pending.drain(..=self.scanned + offset).collect();
                line.pop();
                self.scanned = 0;
                return Ok(Some(line));
            }
            self.scanned = self.pending.len();
            let Some(chunk) = self.ssh.read_stdout(deadline)? else { return Ok(None) };
            self.pending.extend_from_slice(&chunk);
        }
    }

    pub fn target(&self) -> &Target {
        &self.target
    }

    /// Sends `script` and waits for its result, which is `None` if the
    /// connection closed first.
    fn exchange(&mut self, script: &str, deadline: Deadline) -> Result<Option<CommandOutput>> {
        self.ssh.write_stdin(format!("{}\n", BASE64.encode(script)).as_bytes(), deadline)?;
        let Some(line) = self.read_line(deadline)? else {
            // So that ssh's stderr is complete
            let _ = self.ssh.finish(deadline);
            return Ok(None);
        };
        Ok(Some(parse_response(&line)?))
    }

    /// Like [`Session::run`], but for a command that may end the connection,
    /// like a reboot: returns `None` if the connection closed after the
    /// command was sent but before its result came back.
    pub fn run_or_disconnect(&mut self, script: &str, timeout: Duration) -> Result<Option<CommandOutput>> {
        ensure!(!self.broken, "the session to {} broke earlier", self.target);
        let result = self.exchange(script, Deadline::after(timeout));
        if !matches!(result, Ok(Some(_))) {
            self.broken = true;
            self.ssh.kill();
        }
        result.with_context(|| format!("failed to run {script:?} on {}", self.target))
    }

    /// Runs `script` with /bin/sh on the remote machine.
    pub fn run(&mut self, script: &str, timeout: Duration) -> Result<CommandOutput> {
        match self.run_or_disconnect(script, timeout)? {
            Some(output) => Ok(output),
            None => bail!("the connection to {} closed while running {script:?}: {}", self.target, self.ssh.stderr()),
        }
    }

    /// Like [`Session::run`], but fails unless the command exits 0, and
    /// returns its stdout, lossily decoded.
    pub fn run_ok(&mut self, script: &str, timeout: Duration) -> Result<String> {
        let output = self.run(script, timeout)?;
        ensure!(
            output.status == 0,
            "{script:?} on {} exited with status {}: {}",
            self.target,
            output.status,
            output.stderr_text()
        );
        Ok(output.stdout_text())
    }
}

/// A [`Session`] whose ssh has started but isn't known to be ready to run
/// commands yet.
pub struct Opening(Session);

impl Opening {
    /// Starts logging in to `target`.
    pub fn start(ssh: &Ssh, target: &Target) -> Result<Opening> {
        let child = ChildProcess::spawn(ssh.command(target, &["-T"], &sh_c(SESSION_SHELL)))?;
        Ok(Opening(Session { ssh: child, target: target.clone(), pending: Vec::new(), scanned: 0, broken: false }))
    }

    /// A handle that kills the ssh from another thread, which makes
    /// [`Opening::open`] fail (or, if the shell was ready just before,
    /// return a dead session).
    pub fn killer(&self) -> Killer {
        self.0.ssh.killer()
    }

    /// Waits until `deadline` for the session to be ready to run commands.
    /// Failures that trying again won't fix are [`Permanent`].
    pub fn open(self, deadline: Deadline) -> Result<Session> {
        let Opening(mut session) = self;
        loop {
            let Some(line) = session.read_line(deadline).with_context(|| format!("failed to open a session to {}", session.target))? else {
                let stderr = session.ssh.finish(deadline).map(|(_, stderr)| stderr).unwrap_or_default();
                let target = &session.target;
                if is_permanent_failure(&stderr) {
                    return Err(Permanent(format!("failed to open a session to {target}: {stderr}")).into());
                }
                return Err(anyhow!(stderr.trim_end().to_string()).context(format!("failed to open a session to {target}")));
            };
            // Lines before SESSION_READY are what root's shell startup files
            // print; skip them.
            if line == SESSION_READY {
                return Ok(session);
            }
        }
    }
}

impl Session {
    /// Logs in to `target` and waits until it's ready to run commands,
    /// giving up after `timeout`.  Failures that trying again won't fix are
    /// [`Permanent`].  (See [`Opening`] for a login that another thread may
    /// cut short.)
    pub fn open(ssh: &Ssh, target: &Target, timeout: Duration) -> Result<Session> {
        Opening::start(ssh, target)?.open(Deadline::after(timeout))
    }
}

/// Tries to open a session to `target` once per `interval` until one
/// succeeds, `deadline` passes, or a failure is [`Permanent`].
pub fn wait_for_session(ssh: &Ssh, target: &Target, interval: Duration, deadline: Deadline) -> Result<Session> {
    retry(deadline, interval, |deadline| Session::open(ssh, target, deadline.at_most(OPEN_TIMEOUT).remaining()), |_| ())
        .with_context(|| format!("couldn't open a session to {target}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;
    use std::time::Instant;

    #[test]
    fn killing_an_opening_ends_it() {
        // Accepts connections but never speaks SSH, so ssh waits for a
        // banner until its ConnectTimeout.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let target = Target { name: "reboop-test".into(), address: "127.0.0.1".into(), port: listener.local_addr().unwrap().port() };
        let opening = Opening::start(&Ssh::default(), &target).unwrap();
        let killer = opening.killer();
        let started = Instant::now();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(500));
            killer.kill();
        });
        let Err(error) = opening.open(Deadline::after(Duration::from_secs(30))) else { panic!("opened a session to nothing") };
        assert!(started.elapsed() < Duration::from_secs(10), "{error:#}");
        assert!(error.downcast_ref::<Permanent>().is_none(), "{error:#}");
    }

    #[test]
    fn shell_quote_survives_sh() {
        let tricky = r#"it's a "test" with $HOME, `backticks`, \ and newline
"#;
        let output = std::process::Command::new("sh").arg("-c").arg(format!("printf %s {}", shell_quote(tricky))).output().unwrap();
        assert_eq!(String::from_utf8(output.stdout).unwrap(), tricky);
    }

    #[test]
    fn sh_c_survives_sh() {
        let tricky = r#"it's a "test" with $HOME, `backticks`, \ and newline
"#;
        let script = format!("printf %s {}", shell_quote(tricky));
        let output = std::process::Command::new("sh").arg("-c").arg(sh_c(&script)).output().unwrap();
        assert_eq!(String::from_utf8(output.stdout).unwrap(), tricky);
    }

    #[test]
    fn tells_unreachable_servers_from_unwilling_ones() {
        assert!(is_unreachable("ssh: connect to host 10.0.0.5 port 22: Connection refused"));
        assert!(is_unreachable("ssh: connect to host 10.0.0.5 port 22: No route to host"));
        assert!(is_unreachable("kex_exchange_identification: read: Connection reset by peer\r\nConnection reset by 10.0.0.5 port 22"));
        assert!(!is_unreachable("root@10.0.0.5: Permission denied (publickey)."));
        assert!(!is_unreachable("Host key verification failed."));
        assert!(!is_unreachable("ssh: connect to host 10.0.0.5 port 22: Network is unreachable"));
    }

    #[test]
    fn command_dials_the_address_under_the_name() {
        let target = Target { name: "one".into(), address: "10.0.0.1".into(), port: 22 };
        let command = Ssh { extra_args: vec!["-F".into(), "config".into()] }.command(&target, &["-T"], "true");
        let args: Vec<_> = command.get_args().map(|arg| arg.to_str().unwrap()).collect();
        let tail = ["-T", "-F", "config", "-o", "HostName=10.0.0.1", "-p", "22", "root@one", "--", "true"];
        assert_eq!(args[args.len() - tail.len()..], tail);
        assert!(args[..args.len() - tail.len()].contains(&"StrictHostKeyChecking=yes"));
    }

    #[test]
    fn finds_where_ssh_looks_up_host_keys() {
        let files = "userknownhostsfile /home/u/.ssh/known_hosts /home/u/.ssh/known_hosts2\nglobalknownhostsfile /etc/ssh/ssh_known_hosts\n";
        let all_files = ["/home/u/.ssh/known_hosts", "/home/u/.ssh/known_hosts2", "/etc/ssh/ssh_known_hosts"].map(String::from).to_vec();
        let lookup = |config: &str| host_key_lookup(&format!("{config}{files}")).unwrap();
        assert_eq!(lookup("hostname 10.0.0.1\nport 23\n"), ("[10.0.0.1]:23".into(), all_files.clone()));
        assert_eq!(lookup("hostname 10.0.0.1\nport 22\n").0, "10.0.0.1");
        assert_eq!(lookup("hostname 10.0.0.1\nport 23\nhostkeyalias one-initrd\n").0, "one-initrd");
        assert!(host_key_lookup("port 23\n").is_err());
    }

    const KEY_1: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFPvg1L1rFpk2dfNpTMmbziE7Usm8cEjN39U/RbgrAOu";
    const KEY_2: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIP0DVcwfABLko4yMcY5UMAvrByV7eaiCZZRmrTSzykYv";
    const KEY_3: &str = "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBB3oGd+5JwTcjzcw4AmcfpSnLdIxJ4Onwy22KhhfqkLC9xLSlc4oIuFtZ68idaHnts1/NC+QiFJQkgeOnNUhY2Y=";

    #[test]
    fn finds_known_keys_as_ssh_would() {
        let dir = tempfile::tempdir().unwrap();
        let known_hosts = dir.path().join("known_hosts");
        let lines = [
            format!("[127.0.0.1]:2323 {KEY_1} comment"),
            format!("@revoked [127.0.0.1]:2323 {KEY_2}"),
            format!("@cert-authority * {KEY_3}"),
            format!("[127.0.0.*]:2323 {KEY_3}"),
            format!("127.0.0.1 {KEY_2}"),
            format!("[127.0.0.1]:2324 {KEY_2}"),
        ];
        std::fs::write(&known_hosts, lines.join("\n") + "\n").unwrap();
        // known_hosts2, which doesn't exist, doesn't count.
        let missing = dir.path().join("known_hosts2");
        let config = dir.path().join("ssh_config");
        let config_text = format!(
            "Host aliased\n  HostKeyAlias two\nHost *\n  UserKnownHostsFile \"{}\" \"{}\"\n  GlobalKnownHostsFile /dev/null\n",
            known_hosts.display(),
            missing.display()
        );
        std::fs::write(&config, config_text).unwrap();
        let ssh = Ssh { extra_args: vec!["-F".into(), config.display().to_string()] };
        let target = Target { name: "one".into(), address: "127.0.0.1".into(), port: 2323 };
        let key = |text| PublicKey::parse(text).unwrap();

        let known = ssh.known_keys(&target).unwrap();
        assert_eq!(known, KnownKeys { name: "[127.0.0.1]:2323".into(), accepted: vec![key(KEY_1), key(KEY_3)], revoked: vec![key(KEY_2)] });
        // Hashed, as by HashKnownHosts
        let hashed = Command::new("ssh-keygen").args(["-H", "-f"]).arg(&known_hosts).output().unwrap();
        assert!(hashed.status.success(), "{hashed:?}");
        assert_eq!(ssh.known_keys(&target).unwrap(), known);

        let port_22 = ssh.known_keys(&Target { port: 22, ..target.clone() }).unwrap();
        assert_eq!((port_22.name.as_str(), port_22.accepted), ("127.0.0.1", vec![key(KEY_2)]));
        let aliased = ssh.known_keys(&Target { name: "aliased".into(), ..target }).unwrap();
        assert_eq!(aliased.name, "two");
    }

    #[test]
    fn parses_responses() {
        let output = parse_response(b"3 aGk= ").unwrap();
        assert_eq!((output.status, &output.stdout[..], &output.stderr[..]), (3, &b"hi"[..], &b""[..]));
        assert!(parse_response(b"0 aGk=").is_err());
        assert!(parse_response(b"x  ").is_err());
    }

    #[test]
    fn session_shell_protocol() {
        // Run the remote end locally to check the protocol itself.
        let mut child = std::process::Command::new("sh")
            .args(["-c", SESSION_SHELL])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write;
        let mut stdin = child.stdin.take().unwrap();
        let scripts = [
            "printf 'a\\nb'; echo oops >&2; exit 7",
            "cat; echo done",
            "",
            // A background process that writes after its command is done
            "(sleep 0.2; echo a late write, longer than the next output; echo late >&2) &",
            "sleep 0.5; echo on time",
        ];
        for script in scripts {
            writeln!(stdin, "{}", BASE64.encode(script)).unwrap();
        }
        drop(stdin);
        let output = child.wait_with_output().unwrap();
        let text = String::from_utf8(output.stdout).unwrap();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines[0].as_bytes(), SESSION_READY);
        let first = parse_response(lines[1].as_bytes()).unwrap();
        assert_eq!((first.status, first.stdout_text().as_str(), first.stderr_text().as_str()), (7, "a\nb", "oops"));
        let second = parse_response(lines[2].as_bytes()).unwrap();
        assert_eq!((second.status, second.stdout_text().as_str()), (0, "done\n"));
        let third = parse_response(lines[3].as_bytes()).unwrap();
        assert_eq!((third.status, third.stdout.len()), (0, 0));
        let fifth = parse_response(lines[5].as_bytes()).unwrap();
        assert_eq!((fifth.stdout_text().as_str(), fifth.stderr.len()), ("on time\n", 0));
    }
}
