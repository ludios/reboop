//! Finding the LUKS devices a machine's initrd will ask to unlock, testing
//! the password and the initrd's SSH host key beforehand, and unlocking
//! them over SSH to the systemd initrd.

use crate::child::{self, ChildProcess, Killer};
use crate::deadline::{Deadline, Permanent};
use crate::ssh::{OPEN_TIMEOUT, QUICK, Session, Ssh, Target, is_permanent_failure, proxy_command, sh_c, shell_quote};
use anyhow::{Result, anyhow, bail, ensure};
use std::fmt;
use std::process::Command;
use std::time::Duration;
use tracing::{debug, info};

/// The end of systemd's passphrase prompts.  systemd stops echoing input
/// right after printing it.
const PROMPT_END: &str = "(press TAB for no echo)";

/// How long to wait after answering a prompt for either the connection to
/// close (the initrd switching to the real root) or the prompt to come back.
const SETTLE: Duration = Duration::from_secs(60);

#[derive(Debug)]
pub enum UnlockError {
    /// ssh exited before the remote end printed anything, e.g. because the
    /// initrd's sshd isn't up yet.
    Unreachable(String),
    /// A prompt came back after we answered it.  systemd-cryptsetup gives up
    /// after 3 wrong passphrases, so we don't try again.
    WrongPassword { prompt: String },
    Other(anyhow::Error),
}

impl fmt::Display for UnlockError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            UnlockError::Unreachable(stderr) => write!(f, "couldn't reach the initrd: {stderr}"),
            UnlockError::WrongPassword { prompt } => write!(f, "the password was rejected; the initrd asked again: {prompt:?}"),
            UnlockError::Other(error) => write!(f, "{error:#}"),
        }
    }
}

impl std::error::Error for UnlockError {}

impl From<anyhow::Error> for UnlockError {
    fn from(error: anyhow::Error) -> Self {
        UnlockError::Other(error)
    }
}

/// Checks that `password` will get through a terminal intact.
pub fn check_password(password: &str) -> Result<()> {
    if password.is_empty() {
        bail!("the password is empty");
    }
    if password.chars().any(char::is_control) {
        bail!("the password contains control characters, which a terminal would interpret");
    }
    Ok(())
}

/// Sets $root to the device mounted at /, and the positional parameters to
/// the LUKS devices beneath it, each once (lsblk lists a device once per
/// path to it).  Every step is its own command so that under `set -e`, a
/// failure can't pass for a lack of LUKS devices.
const FIND_LUKS_DEVICES: &str = r#"
set -euf
root=$(findmnt -nvo SOURCE /)
tree=$(lsblk -rsnpo PATH,FSTYPE "$root")
devices=$(printf '%s\n' "$tree" | awk '$2 == "crypto_LUKS" && !seen[$1]++ { print $1 }')
set -- $devices
"#;

/// The LUKS devices beneath / on the machine at the other end of `session`,
/// which are what its initrd will ask to unlock.
pub fn luks_devices(session: &mut Session) -> Result<Vec<String>> {
    let script = format!(r#"{FIND_LUKS_DEVICES} for device; do echo "$device"; done"#);
    Ok(session.run_ok(&script, QUICK)?.lines().map(str::to_string).collect())
}

/// After [`FIND_LUKS_DEVICES`], checks that there's one LUKS device, prints
/// "reboop-luks-device DEVICE", and tests whether the password on stdin
/// opens it.
///
/// cryptsetup first tries the device's tokens, which may open it without the
/// password (a TPM2 token, or a keyring token whose key is loaded), and has
/// no flag to skip them, so it's told to use only a type of token that no
/// device has.
const TEST_LUKS_PASSWORD: &str = r#"
if [ $# -ne 1 ]; then
    echo "expected one LUKS device beneath / ($root), found $#: $*" >&2
    exit 1
fi
echo "reboop-luks-device $1"
exec cryptsetup luksOpen --test-passphrase --token-type=reboop-none --key-file=- "$1"
"#;

/// Tests whether `password` opens the LUKS device beneath / on the booted
/// machine at `target`, which is the device its initrd asks to unlock.
/// Returns the device's path and whether the password opens it.
pub fn test_luks_password(ssh: &Ssh, target: &Target, password: &str, deadline: Deadline) -> Result<(String, bool)> {
    check_password(password)?;
    let script = format!("{FIND_LUKS_DEVICES}{TEST_LUKS_PASSWORD}");
    let command = ssh.command(target, &["-T"], &sh_c(&script));
    let output = child::run(command, password.as_bytes(), deadline)?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let device = stdout.lines().find_map(|line| line.strip_prefix("reboop-luks-device "));
    match (device, output.status.code()) {
        (Some(device), Some(0)) => Ok((device.into(), true)),
        // cryptsetup's "No permission (bad passphrase)"
        (Some(device), Some(2)) => Ok((device.into(), false)),
        _ => bail!(
            "failed to test the LUKS password on {target} ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
}

/// The files that the boot loader copies into an initrd from the machine:
/// the sources in the generation's append-initrd-secrets script (`script`),
/// which NixOS writes as a `cp -a SOURCE "$tmp/.initrd-secrets/DEST"` line
/// for each.
fn secret_sources(script: &str) -> Vec<String> {
    script
        .lines()
        .filter_map(|line| {
            let (source, dest) = line.trim().strip_prefix("cp -a ")?.split_once(' ')?;
            dest.starts_with("\"$tmp/.initrd-secrets/").then(|| source.to_string())
        })
        .collect()
}

/// An SSH host key of an initrd's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostKey {
    /// The file on the machine that the boot loader copies into the initrd.
    pub source: String,
    /// The public key, as in known_hosts: "TYPE BASE64".
    pub public: String,
}

impl HostKey {
    /// The key's type, e.g. "ssh-ed25519".
    fn kind(&self) -> &str {
        self.public.split(' ').next().unwrap_or_default()
    }
}

/// What [`host_keys`] has ssh-keygen print on stderr if it can't read a file.
const UNREADABLE: &str = "reboop-unreadable";

/// The SSH host keys that the boot loader copies into `system`'s initrd
/// from the machine at the other end of `session`: the files in `system`'s
/// append-initrd-secrets (if it has one) that are SSH private keys, as they
/// are now, by their public halves.  Fails if a file can't be read.
pub fn host_keys(session: &mut Session, system: &str) -> Result<Vec<HostKey>> {
    let script = shell_quote(&format!("{system}/append-initrd-secrets"));
    let script = session.run_ok(&format!("if [ -e {script} ]; then cat {script}; fi"), QUICK)?;
    let mut keys = Vec::new();
    for source in secret_sources(&script) {
        // ssh-keygen refuses a key file of its user's that others can read
        // or write (as anyone can read the Nix store), but not a pipe.
        let derive = format!("{{ cat {} || echo {UNREADABLE} >&2; }} | ssh-keygen -y -P '' -f /dev/stdin", shell_quote(&source));
        let output = session.run(&derive, QUICK)?;
        let stderr = output.stderr_text();
        let words: Vec<String> = output.stdout_text().split_whitespace().map(str::to_string).collect();
        match &words[..] {
            [kind, base64, ..] if output.status == 0 => keys.push(HostKey { source, public: format!("{kind} {base64}") }),
            _ if stderr.ends_with("invalid format") && !stderr.contains(UNREADABLE) => debug!("{source} isn't an SSH private key"),
            _ => bail!("couldn't read {source}, which {system}'s append-initrd-secrets copies into the initrd: {stderr}"),
        }
    }
    Ok(keys)
}

/// What [`sshd_script`] prints on stderr just before it starts sshd.
const SSHD_STARTING: &str = "reboop-sshd-starting";

/// A script that runs the machine's sshd in inetd mode on its stdin and
/// stdout, with `keys` as its host keys.  sshd refuses a host key file that
/// others can read or write, so it gets copies, in a tmpfs.
fn sshd_script(keys: &[HostKey]) -> String {
    let mut copy = String::new();
    let mut options = String::new();
    for (n, key) in keys.iter().enumerate() {
        copy.push_str(&format!("cat {} >\"$t/{n}\"\n", shell_quote(&key.source)));
        options.push_str(&format!(" -h \"$t/{n}\""));
    }
    format!(
        r#"set -eu
umask 077
t=$(mktemp -d /run/reboop-sshd.XXXXXXXXXX)
trap 'rm -rf "$t"' EXIT
trap 'exit 1' HUP PIPE TERM
sshd=$(command -v sshd) || {{ echo "there isn't an sshd on root's PATH" >&2; exit 1; }}
{copy}echo {SSHD_STARTING} >&2
"$sshd" -i -e -o LogLevel=ERROR -f /dev/null{options}
"#
    )
}

/// Whether ssh accepted the host key of the sshd that [`sshd_script`]
/// started, given what ssh and the ProxyCommand that ran the script printed
/// on stderr (`stderr`): `Ok(())` if ssh said that it couldn't log in
/// (having been told to try nothing but "none"), or else what ssh said of
/// the key.  Fails if `stderr` shows neither, as when the ProxyCommand
/// couldn't log in to the machine, or sshd couldn't start.
fn host_key_verdict(stderr: &str) -> Result<Result<(), String>> {
    let Some((_, after_start)) = stderr.split_once(SSHD_STARTING) else {
        bail!("couldn't start sshd with the initrd's host keys: {}", stderr.trim());
    };
    if is_permanent_failure(after_start) {
        let lines: Vec<&str> = after_start.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
        return Ok(Err(lines.join("\n")));
    }
    ensure!(after_start.contains("Permission denied ("), "ssh didn't say whether it would accept the initrd's host key: {}", after_start.trim());
    Ok(Ok(()))
}

/// An ssh to the initrd's sshd at `target` that runs [`AGENT_COMMAND`],
/// with extra ssh `options`.
fn agent_ssh(ssh: &Ssh, target: &Target, options: &[&str]) -> Command {
    let options = [&["-tt", "-o", "EscapeChar=none"], options].concat();
    ssh.command(target, &options, AGENT_COMMAND)
}

/// What [`check_host_key`] found.
#[derive(Debug)]
pub enum HostKeyCheck {
    /// ssh accepts the initrd's host key, which is one of these.
    Accepted(Vec<HostKey>),
    /// Why it's unknown whether ssh will accept the initrd's host key.
    Unknown(String),
}

/// Makes sure that ssh will accept the host key of the initrd at `initrd`,
/// as `system` has the boot loader copy it into the initrd from the
/// machine at `machine`, at the other end of `session` (see [`host_keys`]).
/// ssh itself decides, as it will for [`Agent::start`]: through a
/// ProxyCommand that logs in to `machine` and runs its sshd with the
/// initrd's host keys (see [`sshd_script`]).  It's unknown whether ssh will
/// if there isn't any host key, or if there are several of a type, since
/// sshd offers only one of each type.
pub fn check_host_key(ssh: &Ssh, machine: &Target, initrd: &Target, session: &mut Session, system: &str) -> Result<HostKeyCheck> {
    let keys = host_keys(session, system)?;
    let secrets = format!("{system}/append-initrd-secrets");
    if keys.is_empty() {
        return Ok(HostKeyCheck::Unknown(format!("none of the files that {secrets} copies into the initrd is an SSH private key")));
    }
    for (n, key) in keys.iter().enumerate() {
        if let Some(other) = keys[n + 1..].iter().find(|other| other.kind() == key.kind()) {
            let kind = key.kind();
            let why = format!("{secrets} copies several {kind} private keys into the initrd ({} and {}), and sshd offers one of each type", key.source, other.source);
            return Ok(HostKeyCheck::Unknown(why));
        }
    }

    let proxy = proxy_command(&ssh.command(machine, &["-T"], &sh_c(&sshd_script(&keys))));
    let timeout = format!("ConnectTimeout={}", OPEN_TIMEOUT.as_secs());
    // The verdict is in ssh's messages, and the ProxyCommand pipes bytes
    // and is quoted for sh.
    let options = [
        "-o", &format!("ProxyCommand={proxy}"),
        "-o", "ProxyUseFdpass=no",
        "-o", "PreferredAuthentications=none",
        "-o", "LogLevel=ERROR",
        "-o", &timeout,
    ];
    let mut command = agent_ssh(ssh, initrd, &options);
    command.env("SHELL", "/bin/sh");
    let output = child::run(command, b"", Deadline::after(OPEN_TIMEOUT + QUICK))?;
    if let Err(refusal) = host_key_verdict(&String::from_utf8_lossy(&output.stderr))? {
        let name = if initrd.port == 22 { initrd.address.clone() } else { format!("[{}]:{}", initrd.address, initrd.port) };
        let lines: Vec<String> = keys.iter().map(|key| format!("{name} {}", key.public)).collect();
        bail!(
            "ssh wouldn't accept the initrd's host key:\n{refusal}\nThe initrd's keys (read over SSH from the machine), as known_hosts lines:\n{}",
            lines.join("\n")
        );
    }
    Ok(HostKeyCheck::Accepted(keys))
}

/// Removes terminal escape sequences, which systemd uses for colors.
fn strip_escapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match chars.next() {
            // CSI: parameters, then a final byte in @..~
            Some('[') => {
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            // OSC: ends with BEL or ESC \
            Some(']') => {
                while let Some(c) = chars.next() {
                    if c == '\x07' || (c == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// The prompt at the end of `screen` (the text before [`PROMPT_END`] on the
/// last line), if the last line is a complete passphrase prompt.
fn find_prompt(screen: &[u8]) -> Option<String> {
    let text = strip_escapes(&String::from_utf8_lossy(screen));
    let last_line = text.rsplit('\n').next()?.trim();
    Some(last_line.strip_suffix(PROMPT_END)?.trim().to_string())
}

/// `screen` as text, for error messages, without `password` in case the
/// terminal echoed it.
fn redact(screen: &[u8], password: &str) -> String {
    String::from_utf8_lossy(screen).replace(password, "<password>")
}

/// What to run over SSH to the initrd: systemd's password agent, but only
/// in an initrd (which has /etc/initrd-release), so that whatever else
/// might answer on the initrd's port, like the booted system, isn't given
/// the password.  --watch rather than the default --query, which exits if
/// the initrd hasn't asked for a passphrase yet.
const AGENT_COMMAND: &str = "test -e /etc/initrd-release || { echo 'not an initrd'; exit 1; }; exec systemd-tty-ask-password-agent --watch";

/// An ssh to the initrd's sshd that runs systemd's password agent there,
/// which [`Agent::unlock`] answers the passphrase prompts through.
pub struct Agent<'a> {
    ssh: ChildProcess,
    target: Target,
    password: &'a str,
}

impl<'a> Agent<'a> {
    /// Checks `password` (see [`check_password`]) and starts connecting to
    /// the initrd's sshd at `target`.
    pub fn start(ssh: &Ssh, target: &Target, password: &'a str) -> Result<Agent<'a>, UnlockError> {
        check_password(password)?;
        Ok(Agent { ssh: ChildProcess::spawn(agent_ssh(ssh, target, &[]))?, target: target.clone(), password })
    }

    /// A handle that kills the ssh from another thread, which ends
    /// [`Agent::unlock`]: with an error, unless it had already answered a
    /// prompt.
    pub fn killer(&self) -> Killer {
        self.ssh.killer()
    }

    /// Answers each passphrase prompt with the password.
    ///
    /// Returns the prompts it answered once the connection closes, or once
    /// [`SETTLE`] (or `deadline`) passes after the last answer with no new
    /// prompt.  Fails if a prompt comes back, since that means the password
    /// is wrong.
    pub fn unlock(self, deadline: Deadline) -> Result<Vec<String>, UnlockError> {
        let Agent { ssh: mut child, target, password } = self;
        // Output since the last answer
        let mut screen = Vec::new();
        let mut received_output = false;
        let mut answered: Vec<String> = Vec::new();
        let mut settled = None;

        loop {
            let wait_until = settled.map_or(deadline, |settled: Deadline| settled.min(deadline));
            match child.read_stdout(wait_until) {
                Ok(Some(chunk)) => {
                    received_output = true;
                    screen.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Err(_) if !answered.is_empty() => {
                    info!("no new prompt since the last answer; assuming the initrd is done with us");
                    return Ok(answered);
                }
                Err(error) => {
                    let screen = redact(&screen, password);
                    return Err(error.context(format!("waiting for a passphrase prompt from {target}; output so far: {screen:?}")).into());
                }
            }
            if let Some(prompt) = find_prompt(&screen) {
                if answered.contains(&prompt) {
                    return Err(UnlockError::WrongPassword { prompt });
                }
                info!("answering {prompt:?}");
                child.write_stdin(format!("{password}\n").as_bytes(), deadline)?;
                answered.push(prompt);
                screen.clear();
                settled = Some(Deadline::after(SETTLE));
            }
        }

        let stderr = child.finish(deadline).map(|(_, stderr)| stderr).unwrap_or_default();
        if !answered.is_empty() {
            Ok(answered)
        } else if !received_output && is_permanent_failure(&stderr) {
            Err(anyhow::Error::new(Permanent(format!("couldn't log in to the initrd at {target}: {stderr}"))).into())
        } else if !received_output {
            Err(UnlockError::Unreachable(stderr))
        } else {
            let screen = redact(&screen, password);
            Err(anyhow!("the connection to {target} closed before any passphrase prompt; output: {screen:?} {stderr}").into())
        }
    }
}

/// Connects to the initrd's sshd at `target` and answers its passphrase
/// prompts with `password` (see [`Agent::unlock`]).
pub fn unlock(ssh: &Ssh, target: &Target, password: &str, deadline: Deadline) -> Result<Vec<String>, UnlockError> {
    Agent::start(ssh, target, password)?.unlock(deadline)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROMPT: &str = "\x1b[0;1;39m🔐 Please enter passphrase for disk root: \x1b[0;38;5;245m(press TAB for no echo) \x1b[0m";

    #[test]
    fn finds_complete_prompts_only() {
        assert_eq!(find_prompt(PROMPT.as_bytes()).as_deref(), Some("🔐 Please enter passphrase for disk root:"));
        let partial = PROMPT.split("(press").next().unwrap();
        assert_eq!(find_prompt(partial.as_bytes()), None);
        assert_eq!(find_prompt(b""), None);
        // A prompt that was already answered, with the echoed asterisks
        let answered = format!("{PROMPT}\x08 \x08\x08 \x08*****\r\n");
        assert_eq!(find_prompt(answered.as_bytes()), None);
        let asked_again = format!("{answered}{PROMPT}");
        assert_eq!(find_prompt(asked_again.as_bytes()).as_deref(), Some("🔐 Please enter passphrase for disk root:"));
    }

    #[test]
    fn finds_the_sources_of_initrd_secrets() {
        let script = r#"#!/nix/store/w6nf5sb640xbg53q0fyh1fhcpb17ppg4-bash-interactive-5.3p20/bin/bash -e
tmp=$(mktemp -d ${TMPDIR:-/tmp}/initrd-secrets.XXXXXXXXXX)

mkdir -p $(dirname "$tmp/.initrd-secrets//var/secrets/initrd/ssh_host_rsa_key")
cp -a /var/secrets/initrd/ssh_host_rsa_key "$tmp/.initrd-secrets//var/secrets/initrd/ssh_host_rsa_key"

mkdir -p $(dirname "$tmp/.initrd-secrets//etc/ssh/ssh_host_ed25519_key")
cp -a /nix/store/aaa-ssh_host_ed25519_key "$tmp/.initrd-secrets//etc/ssh/ssh_host_ed25519_key"

"#;
        assert_eq!(secret_sources(script), ["/var/secrets/initrd/ssh_host_rsa_key", "/nix/store/aaa-ssh_host_ed25519_key"]);
        assert_eq!(secret_sources("#!/bin/bash -e\nexit 0\n"), Vec::<String>::new());
    }

    #[test]
    fn tells_what_ssh_said_of_the_host_key() {
        let started = format!("{SSHD_STARTING}\n");
        let accepted = format!("{started}root@one: Permission denied (publickey,password,keyboard-interactive).\r\n");
        assert_eq!(host_key_verdict(&accepted).unwrap(), Ok(()));
        let unknown = format!("{started}No ED25519 host key is known for [10.0.0.1]:23 and you have requested strict checking.\r\nHost key verification failed.\r\n");
        assert_eq!(
            host_key_verdict(&unknown).unwrap(),
            Err("No ED25519 host key is known for [10.0.0.1]:23 and you have requested strict checking.\nHost key verification failed.".into())
        );
        // A refusal counts, whatever else was said.
        let refused = format!("{started}rm: Permission denied (it says)\nHost key verification failed.\n");
        assert!(host_key_verdict(&refused).unwrap().is_err());
        // The ProxyCommand's own login was refused, before sshd started.
        assert!(host_key_verdict("root@one: Permission denied (publickey).\r\nConnection closed by UNKNOWN port 65535\r\n").is_err());
        assert!(host_key_verdict(&format!("{started}Connection closed by UNKNOWN port 65535\r\n")).is_err());
    }

    #[test]
    fn sshd_script_copies_the_keys() {
        let key = |source: &str| HostKey { source: source.into(), public: "ssh-ed25519 AAAA".into() };
        let script = sshd_script(&[key("/a"), key("/it's")]);
        assert!(script.contains("cat '/a' >\"$t/0\"\ncat '/it'\\''s' >\"$t/1\"\n"), "{script}");
        assert!(script.ends_with(" -f /dev/null -h \"$t/0\" -h \"$t/1\"\n"), "{script}");
    }

    #[test]
    fn strips_escapes() {
        assert_eq!(strip_escapes("a\x1b[1;2mb\x1b]0;title\x07c\x1b]8;;x\x1b\\d"), "abcd");
    }

    #[test]
    fn checks_passwords() {
        assert!(check_password("correct horse ~. battery").is_ok());
        assert!(check_password("").is_err());
        assert!(check_password("two\nlines").is_err());
        assert!(check_password("ctrl\x03c").is_err());
    }
}
