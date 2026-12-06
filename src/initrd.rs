//! Finding the LUKS devices a machine's initrd will ask to unlock, testing
//! the password and the initrd's SSH host key beforehand, and unlocking
//! them over SSH to the systemd initrd.

use crate::child::{self, ChildProcess, Killer};
use crate::deadline::{Deadline, Permanent};
use crate::ssh::{KnownKeys, PublicKey, QUICK, Session, Ssh, Target, is_permanent_failure, sh_c, shell_quote};
use anyhow::{Result, anyhow, bail, ensure};
use std::fmt;
use std::time::Duration;
use tracing::info;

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
    pub key: PublicKey,
}

/// The SSH host keys that the boot loader copies into `system`'s initrd
/// from the machine at the other end of `session`: the public halves of
/// the files in `system`'s append-initrd-secrets that are SSH private keys,
/// as they are now.  (The private halves stay on the machine.)  Fails if
/// none are.
pub fn host_keys(session: &mut Session, system: &str) -> Result<Vec<HostKey>> {
    let script_path = format!("{system}/append-initrd-secrets");
    let script = session.run_ok(&format!("cat {}", shell_quote(&script_path)), QUICK)?;
    let mut keys = Vec::new();
    let mut not_keys = Vec::new();
    for source in secret_sources(&script) {
        // ssh-keygen refuses a key file that others can read, as one from
        // the Nix store is, but not a pipe.
        let derive = format!("cat {} | ssh-keygen -y -P '' -f /dev/stdin", shell_quote(&source));
        let output = session.run(&derive, QUICK)?;
        if output.status == 0 {
            keys.push(HostKey { source, key: PublicKey::parse(&output.stdout_text())? });
        } else {
            not_keys.push(format!("{source} ({})", output.stderr_text().replace('\n', "; ")));
        }
    }
    if keys.is_empty() {
        let copied = if not_keys.is_empty() { "it copies none".to_string() } else { not_keys.join(", ") };
        bail!("found no SSH host key among the files that {script_path} copies into the initrd ({copied})");
    }
    Ok(keys)
}

/// Why ssh wouldn't accept an initrd that has the host keys `keys`, given
/// what known_hosts has for the initrd (`known`); empty if ssh would.
///
/// ssh asks for a type of key that known_hosts has for the host, if the
/// host has one, so each of the initrd's keys of such a type has to be
/// there, as well as at least one key.
pub fn host_key_problems(keys: &[HostKey], known: &KnownKeys) -> Vec<String> {
    let name = &known.name;
    let mut problems = Vec::new();
    for HostKey { source, key } in keys {
        let kind = &key.kind;
        if known.revoked.contains(key) {
            problems.push(format!("known_hosts revokes the initrd's {kind} key (from {source})"));
        } else if !known.accepted.contains(key) && known.accepted.iter().any(|known| known.kind == *kind) {
            problems.push(format!("known_hosts has another {kind} key for {name} than the initrd's (from {source})"));
        }
    }
    if !keys.iter().any(|HostKey { key, .. }| known.accepted.contains(key)) {
        let lines: Vec<String> = keys.iter().map(|HostKey { key, .. }| format!("{name} {key}")).collect();
        problems.push(format!(
            "known_hosts has none of the initrd's keys for {name}; these lines, read over SSH from the machine, would trust them:\n{}",
            lines.join("\n")
        ));
    }
    problems
}

/// Makes sure that ssh will accept the host key of the initrd at `target`,
/// as `system` has the boot loader copy it into the initrd from the
/// machine at the other end of `session` (see [`host_keys`] and
/// [`host_key_problems`]).  Returns the name that ssh knows the key under.
pub fn check_host_key(ssh: &Ssh, target: &Target, session: &mut Session, system: &str) -> Result<String> {
    let keys = host_keys(session, system)?;
    let known = ssh.known_keys(target)?;
    let problems = host_key_problems(&keys, &known);
    ensure!(problems.is_empty(), "ssh wouldn't accept the initrd's host key: {}", problems.join("; "));
    Ok(known.name)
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
        let command = ssh.command(target, &["-tt", "-o", "EscapeChar=none"], AGENT_COMMAND);
        Ok(Agent { ssh: ChildProcess::spawn(command)?, target: target.clone(), password })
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

    fn host_key(source: &str, kind: &str, base64: &str) -> HostKey {
        HostKey { source: source.into(), key: PublicKey { kind: kind.into(), base64: base64.into() } }
    }

    #[test]
    fn finds_host_key_problems() {
        let ed25519 = host_key("/ed", "ssh-ed25519", "AAAAed");
        let rsa = host_key("/rsa", "ssh-rsa", "AAAArsa");
        let other_ed25519 = PublicKey { kind: "ssh-ed25519".into(), base64: "AAAAold".into() };
        let known = |accepted: &[&PublicKey], revoked: &[&PublicKey]| KnownKeys {
            name: "[10.0.0.1]:23".into(),
            accepted: accepted.iter().map(|&key| key.clone()).collect(),
            revoked: revoked.iter().map(|&key| key.clone()).collect(),
        };
        let keys = [ed25519.clone(), rsa.clone()];

        // One known key will do, if ssh won't ask for the other's type.
        assert_eq!(host_key_problems(&keys, &known(&[&ed25519.key], &[])), Vec::<String>::new());
        assert_eq!(host_key_problems(&keys, &known(&[&rsa.key, &other_ed25519], &[])), [
            "known_hosts has another ssh-ed25519 key for [10.0.0.1]:23 than the initrd's (from /ed)"
        ]);
        assert_eq!(host_key_problems(&keys, &known(&[&ed25519.key, &rsa.key], &[&rsa.key])), [
            "known_hosts revokes the initrd's ssh-rsa key (from /rsa)"
        ]);
        assert_eq!(host_key_problems(&keys[..1], &known(&[&other_ed25519], &[])), [
            "known_hosts has another ssh-ed25519 key for [10.0.0.1]:23 than the initrd's (from /ed)",
            "known_hosts has none of the initrd's keys for [10.0.0.1]:23; these lines, read over SSH from the machine, would trust them:\n\
             [10.0.0.1]:23 ssh-ed25519 AAAAed",
        ]);
        assert_eq!(host_key_problems(&keys, &known(&[], &[])).len(), 1);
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
