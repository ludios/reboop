//! `reboop bounce`: reboots a machine that's okay to reboot, unlocks its
//! LUKS device from the initrd if it has one, shows how it came back, and
//! scrubs its btrfs filesystems, unless a scrub found them clean lately;
//! `reboop catch`, which does what comes after the reboot, for a machine
//! that was rebooted some other way; and `reboop stop`, which shuts down a
//! machine that's okay to shut down.

use crate::boot::DefaultBoot;
use crate::btrfs::{self, ScrubState};
use crate::config::{self, Machine};
use crate::deadline::{Deadline, Permanent, retry};
use crate::facts::{self, Job, Systems};
use crate::human::{self, Style::{Bold, Red}};
use crate::initrd::{self, Agent, UnlockError};
use crate::passwords;
use crate::preflight::{self, Facts};
use crate::printer::{Printer, indented_list};
use crate::reboot::{self, Down, Stopped};
use crate::resume::{self, Capture, Purpose};
use crate::ssh::{OPEN_TIMEOUT, Opening, QUICK, Session, Ssh, is_unreachable};
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::net::Ipv4Addr;
use std::thread::{self, sleep};
use std::time::Duration;
use tracing::debug;

/// How long each of a machine's stop_services gets to stop.
const STOP_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// How often to try reaching a machine that's rebooting or shutting down.
const RETRY_INTERVAL: Duration = Duration::from_secs(15);

/// How long a machine gets from being asked to reboot until it accepts SSH
/// again: to shut down, get through its firmware, wait at the initrd, and
/// boot.
const RETURN_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// How long systemd gets to finish starting up once the machine accepts SSH,
/// before the postflight goes on with startup unfinished.  (A unit can hold
/// startup up for hours, e.g. by retrying a request that a server has
/// rate-limited.)
const STARTUP_TIMEOUT: Duration = Duration::from_secs(3 * 60);

/// How often to check on systemd's starting up.
const STARTUP_INTERVAL: Duration = Duration::from_secs(2);

/// How long a machine gets from being asked to shut down until it stops
/// accepting SSH.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// How often to check on a scrub.
const SCRUB_INTERVAL: Duration = Duration::from_secs(2);

/// How long a scrub may take: days more than a big disk needs.
const SCRUB_TIMEOUT: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// How a bounce or stop ended, short of an error.
#[derive(Debug)]
pub enum Outcome {
    /// The machine wasn't okay to reboot or shut down, for these reasons, so
    /// it wasn't.  If that only turned out once its stop_services were
    /// stopped, they're left stopped.
    NotOkay(Vec<String>),
    /// The machine was rebooted or shut down, with these problems, which are
    /// none if all is well.
    Done(Vec<String>),
}

impl Outcome {
    /// The exit status for it: 0 if all is well, 1 if there were problems,
    /// or 2 if the machine wasn't okay to reboot or shut down.
    pub fn exit_status(&self) -> u8 {
        match self {
            Outcome::Done(problems) if problems.is_empty() => 0,
            Outcome::Done(_) => 1,
            Outcome::NotOkay(_) => 2,
        }
    }
}

/// Makes sure that `machine`'s initrd will be where bounce looks for it, given
/// what the boot loader will boot (`boots`): that it won't take a static
/// address (ip=) other than the machine's.
fn check_initrd_addresses(machine: &Machine, boots: &[DefaultBoot]) -> Result<()> {
    for boot in boots {
        let addresses = boot.initrd_addresses();
        let elsewhere = !addresses.is_empty() && !addresses.contains(&machine.ipv4);
        let addresses: Vec<_> = addresses.iter().map(Ipv4Addr::to_string).collect();
        let loader = &boot.loader;
        let entry  = &boot.entry;
        let ipv4   = machine.ipv4;
        ensure!(!elsewhere, "{loader}'s default, {entry:?}, has the initrd take {} (ip=), not {ipv4}", addresses.join(" and "));
    }
    Ok(())
}

/// Makes sure that ssh will accept the host key of `machine`'s initrd, as
/// the system profile `system` has the boot loader copy it in from the
/// machine at the other end of `session` (see [`initrd::check_host_key`]),
/// telling the user; or warns that it's unknown whether ssh will, if
/// `system` doesn't have the boot loader copy an SSH private key into the
/// initrd.
fn check_initrd_host_key(ssh: &Ssh, machine: &Machine, session: &mut Session, system: &str, printer: &mut Printer) -> Result<()> {
    let keys = initrd::check_host_key(ssh, &machine.target(), &machine.initrd_target(), session, system)?;
    if keys.is_empty() {
        let unknown = "so it's unknown whether ssh will accept the initrd's host key";
        printer.styled_line(Bold, &format!("{}: {system} doesn't have the boot loader copy an SSH private key into the initrd, {unknown}", machine.hostname));
    } else {
        printer.line("ssh will accept the initrd's host key");
    }
    Ok(())
}

/// The password that `machine`'s initrd will ask for, if any: if `machine`
/// (at the other end of `session`) has a LUKS device beneath /, gets it from
/// `password`, and makes sure that it opens the device; and makes sure,
/// given `facts`, that the initrd will be where bounce looks for it (see
/// [`check_initrd_addresses`]) and that ssh will accept its host key (see
/// [`check_initrd_host_key`]).
fn password_for_initrd(
    ssh: &Ssh,
    machine: &Machine,
    session: &mut Session,
    facts: &Facts,
    password: impl FnOnce() -> Result<String>,
    printer: &mut Printer,
) -> Result<Option<String>> {
    let hostname = &machine.hostname;
    if initrd::luks_devices(session)?.is_empty() {
        printer.line("There's no LUKS device beneath /, so there'll be nothing to unlock");
        return Ok(None);
    }
    check_initrd_addresses(machine, &facts.boot)?;
    check_initrd_host_key(ssh, machine, session, &facts.systems.default, printer)?;
    let password = password().with_context(|| format!("couldn't get the stored LUKS password (`reboop set-luks-password {hostname}` sets it)"))?;
    let deadline = Deadline::after(OPEN_TIMEOUT + QUICK);
    let (device, opens) = initrd::test_luks_password(ssh, &machine.target(), &password, deadline)?;
    ensure!(opens, "the stored LUKS password doesn't open {device} (`reboop set-luks-password {hostname}` replaces it)");
    printer.line(&format!("The stored LUKS password opens {}", printer.bold(&device)));
    Ok(Some(password))
}

/// Stops `machine`'s stop_services in order, over `session`, along with the
/// active units that trigger them (see [`reboot::stop_unit`]), adding
/// each service, and the units that trigger it, to `stopped` once they're
/// stopped (leaving out services the machine doesn't have).  Fails, with
/// the machine still up, if stopping one fails; `stopped` then has the
/// units stopped before that service, and the error says that that service,
/// and the units that trigger it, may be stopped too.  Returns the problems:
/// services that systemd doesn't say stopped cleanly.
fn stop_services(machine: &Machine, session: &mut Session, stopped: &mut Vec<String>, printer: &mut Printer) -> Result<Vec<String>> {
    let mut problems = Vec::new();
    for service in &machine.stop_services {
        // stop_unit can fail after systemctl has stopped some of the units
        // or all of them, as when the connection breaks while it waits.
        let failed = || format!("couldn't finish stopping {service} ({service}, and the units that trigger it, may be stopped now)");
        let (outcome, triggers) = reboot::stop_unit(session, service, STOP_TIMEOUT).with_context(failed)?;
        if !triggers.is_empty() {
            let bold: Vec<String> = triggers.iter().map(|trigger| printer.bold(trigger)).collect();
            printer.line(&format!("Stopped the units that trigger {}: {}", printer.bold(service), bold.join(", ")));
        }
        stopped.extend(triggers);
        match outcome {
            Stopped::Cleanly => printer.line(&format!("{} is stopped", printer.bold(service))),
            Stopped::Uncleanly(result) => {
                let problem = format!("{service} is stopped, but systemd's result for it is {result}, not success");
                printer.styled_line(Red, &problem);
                problems.push(problem);
            }
            Stopped::NotLoaded => {
                printer.line(&format!("There's no {} to stop", printer.bold(service)));
                continue;
            }
        }
        stopped.push(service.clone());
    }
    Ok(problems)
}

/// What a check of a machine found: what was wanted if it's okay to take
/// down, or else the reasons not to.
type Checked<T> = Result<T, Vec<String>>;

/// Opens a session to `machine` and checks whether it's okay to take
/// `down`, telling the user.  Returns the session and the facts if so, or
/// else the reasons not to.
fn check(ssh: &Ssh, machine: &Machine, down: Down, printer: &mut Printer) -> Result<Checked<(Session, Facts)>> {
    let hostname = &machine.hostname;
    printer.line(&format!("Checking whether {hostname} is okay to {}", down.verb()));
    let mut session = Session::open(ssh, &machine.target(), OPEN_TIMEOUT)?;
    let facts = preflight::gather(&mut session, hostname)?;
    let blockers = preflight::blockers(machine, &facts);
    if !blockers.is_empty() {
        printer.styled_line(Red, &indented_list(&format!("Not {} {hostname}:", down.gerund()), &blockers));
        return Ok(Err(blockers));
    }
    Ok(Ok((session, facts)))
}

/// Checks again whether `machine` (at the other end of `session`) is okay to
/// take down, as testing the password and stopping services take a while,
/// during which a timer, say, may have started an upgrade or scrub.
/// Stopping services changes the load and network traffic, so those don't
/// count.  If it's to be unlocked after a reboot, the initrd of the system
/// profile `initrd_system` having been checked, also makes sure that the
/// initrd will still be where bounce looks for it, and if the profile has
/// changed, that ssh will accept the new one's host key (see
/// [`check_initrd_host_key`], which tells the user).  Returns the facts and
/// the reasons not to (none if it's okay).
fn check_again(ssh: &Ssh, machine: &Machine, session: &mut Session, initrd_system: Option<&str>, printer: &mut Printer) -> Result<(Facts, Vec<String>)> {
    let facts = preflight::gather(session, &machine.hostname)?;
    if let Some(system) = initrd_system {
        check_initrd_addresses(machine, &facts.boot)?;
        if facts.systems.default != system {
            check_initrd_host_key(ssh, machine, session, &facts.systems.default, printer)?;
        }
    }
    let blockers = preflight::blockers_ignoring_load_and_network(machine, &facts);
    Ok((facts, blockers))
}

/// Saves what's in the machine's tmux servers (as `facts` has it) on the
/// machine, for taking it `down`, as the capture to bring back once it's up
/// again (see [`resume::restore_pending`]) if there's anything in them,
/// telling the user what that will run again.  If there isn't, a pending
/// capture that was taken for a reboot or shutdown during this boot (one
/// that didn't happen) is no longer pending.
fn save_for_resume(session: &mut Session, facts: &Facts, down: Down, machine: &Machine, printer: &mut Printer) -> Result<()> {
    let purpose = match down {
        Down::Reboot   => Purpose::Reboot,
        Down::Shutdown => Purpose::Shutdown,
    };
    let capture = Capture::new(purpose, &facts.boot_id, facts.tmux.clone());
    let path = resume::save(session, &capture, !capture.servers.is_empty())?;
    if capture.servers.is_empty() {
        // One pending from a reboot or shutdown that didn't happen describes
        // servers that are gone now, which aren't to be brought back.
        return resume::forget_outlived(session, &facts.boot_id);
    }
    resume::tell_saved(&path, &capture, machine, printer);
    Ok(())
}

/// Stops `machine`'s stop_services over `session` (see [`stop_services`]),
/// checks again whether it's okay to take `down` (see [`check_again`],
/// which `initrd_system` is for), and saves what's in its tmux servers (see
/// [`save_for_resume`]), telling the user.  Returns the facts and the
/// problems so far (services that didn't stop cleanly) if so; or else the
/// reasons not to.  Whenever this function doesn't return the facts (on
/// returning reasons not to, or an error, even one from partway through
/// stopping the services), it lists the units that [`stop_services`]
/// stopped, which it leaves stopped.
fn stop_and_check_again(
    ssh: &Ssh,
    machine: &Machine,
    session: &mut Session,
    down: Down,
    initrd_system: Option<&str>,
    printer: &mut Printer,
) -> Result<Checked<(Facts, Vec<String>)>> {
    let hostname = &machine.hostname;
    let mut stopped = Vec::new();
    let mut stop_and_check = || -> Result<Checked<(Facts, Vec<String>)>> {
        let problems = stop_services(machine, session, &mut stopped, printer)?;
        printer.line(&format!("Checking again whether {hostname} is okay to {}", down.verb()));
        let (facts, blockers) = check_again(ssh, machine, session, initrd_system, printer)?;
        if !blockers.is_empty() {
            printer.styled_line(Red, &indented_list(&format!("Not {} {hostname} after all:", down.gerund()), &blockers));
            return Ok(Err(blockers));
        }
        save_for_resume(session, &facts, down, machine, printer)?;
        Ok(Ok((facts, problems)))
    };
    let checked = stop_and_check();
    let going_down = matches!(checked, Ok(Ok(_)));
    if !going_down && !stopped.is_empty() {
        printer.styled_line(Red, &indented_list(&format!("Still stopped on {hostname}:"), &stopped));
    }
    checked
}

/// Shows on `printer`'s progress line why the last try at something
/// failed: the last non-blank line of the innermost message in `error`'s
/// chain that has one, since the line before says what it's trying.
fn show_last_try(printer: &mut Printer, error: &anyhow::Error) {
    let last_line = |message: String| message.lines().map(str::trim).rfind(|line| !line.is_empty()).map(str::to_string);
    let reason = error.chain().rev().find_map(|cause| last_line(cause.to_string())).unwrap_or_default();
    printer.progress(&format!("Latest try: {reason}"));
}

/// Where a machine coming back from a reboot was found.
enum Found {
    /// Back, at the other end of this session.
    Back(Session),
    /// At its initrd, which took the password at these prompts.
    Unlocked(Vec<String>),
}

/// Waits for `machine` to be back from a reboot: up (past its initrd), not
/// shutting down, and in a boot other than `old_boot_id` (if known).  Or,
/// given a `password`, for its initrd to take it, if the initrd comes first.
/// Tries once per [`RETRY_INTERVAL`] until `deadline`, passing each failed
/// try to `on_retry`.
fn wait_for_return(
    ssh: &Ssh,
    machine: &Machine,
    old_boot_id: Option<&str>,
    password: Option<&str>,
    deadline: Deadline,
    on_retry: impl FnMut(&anyhow::Error),
) -> Result<Found> {
    let target        = machine.target();
    let initrd_target = machine.initrd_target();
    // Finishes logging in through `opening`, and checks that it's to the
    // machine back from its reboot.
    let back = |opening: Opening, deadline: Deadline| -> Result<Session> {
        let mut session = opening.open(deadline.at_most(OPEN_TIMEOUT))?;
        if let Some(old_boot_id) = old_boot_id {
            ensure!(facts::boot_id(&mut session)? != old_boot_id, "it hasn't rebooted yet");
        }
        ensure!(facts::system_state(&mut session)? != "stopping", "it's shutting down");
        Ok(session)
    };
    // Logs in through `opening` and unlocks the initrd through `agent` at
    // once, killing the loser's ssh, since a connection to a machine that's
    // down can take ssh's ConnectTimeout to fail, which would hold up the
    // other.  Returns both errors when neither wins.
    let race = |opening: Opening, agent: Agent<'_>, deadline: Deadline| -> Result<Found, (anyhow::Error, UnlockError)> {
        let kill_opening = opening.killer();
        let kill_agent   = agent.killer();
        let (came_back, unlocked) = thread::scope(|scope| {
            let unlocking = scope.spawn(|| {
                let unlocked = agent.unlock(deadline);
                if unlocked.is_ok() {
                    kill_opening.kill();
                }
                unlocked
            });
            let came_back = back(opening, deadline);
            if came_back.is_ok() {
                kill_agent.kill();
            }
            (came_back, unlocking.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
        });
        // The loser's result means nothing, since it may have been killed.
        // Both can win, when the kill comes just after the session's checks,
        // and then the session may be dead; the next try opens a fresh one.
        match (came_back, unlocked) {
            (_, Ok(prompts)) => Ok(Found::Unlocked(prompts)),
            (Ok(session), Err(_)) => Ok(Found::Back(session)),
            (Err(error), Err(unlock_error)) => Err((error, unlock_error)),
        }
    };
    // Failures to unlock, other than an unreachable initrd, are returned
    // inside Ok so that retry doesn't try again.
    let attempt = |deadline: Deadline| -> Result<Result<Found, UnlockError>> {
        let opening = Opening::start(ssh, &target)?;
        let Some(password) = password else {
            return Ok(Ok(Found::Back(back(opening, deadline)?)));
        };
        let agent = match Agent::start(ssh, &initrd_target, password) {
            Ok(agent) => agent,
            Err(fatal) => return Ok(Err(fatal)),
        };
        let (error, unlock_error) = match race(opening, agent, deadline) {
            Ok(found) => return Ok(Ok(found)),
            Err(errors) => errors,
        };
        match unlock_error {
            // Until it's unlocked, it's likelier to be at its initrd than up,
            // so it's the initrd's failure that's passed on (like its
            // refusing the user's key), unless ssh_port's is Permanent.
            UnlockError::Unreachable(stderr) if error.downcast_ref::<Permanent>().is_none() => {
                debug!("{target} isn't back: {error:#}");
                Err(anyhow!(stderr.trim_end().to_string()).context(format!("couldn't reach the initrd at {initrd_target}")))
            }
            UnlockError::Unreachable(_) => Err(error),
            fatal => Ok(Err(fatal)),
        }
    };
    let found = retry(deadline, RETRY_INTERVAL, attempt, on_retry).with_context(|| format!("{} didn't come back", machine.hostname))?;
    Ok(found?)
}

/// What's wrong with how a machine came back, given its `systems`, systemd's
/// `state` of it (from [`facts::wait_until_booted`]) and `jobs` just after
/// that (summarized if it was still booting, since they're what held it
/// up), and its `failed_units`.  It should have booted its system profile.
fn postflight_problems(systems: &Systems, state: &str, jobs: &[Job], failed_units: &[String]) -> Vec<String> {
    let mut problems = Vec::new();
    // "degraded" means there are failed units, which get their own problem.
    if facts::is_booting(state) {
        // In the past tense, since the problems are shown after the tmux
        // restore and the scrubs, by when startup may have finished
        let timeout = human::seconds(STARTUP_TIMEOUT.as_secs());
        problems.push(format!("systemd hadn't finished starting up after {timeout}, with {}", facts::jobs_summary(jobs)));
    } else if state != "running" && state != "degraded" {
        problems.push(format!("systemd says the system is {state}"));
    }
    if !failed_units.is_empty() {
        problems.push(format!("failed units: {}", failed_units.join(", ")));
    }
    if systems.booted != systems.default {
        problems.push(format!("booted {}, not {}", systems.booted, systems.default));
    }
    if systems.running_kernel != systems.default_kernel {
        problems.push(format!("booted kernel {}, not {}", systems.running_kernel, systems.default_kernel));
    }
    problems
}

/// Waits for the machine at the other end of `session` to finish starting
/// up (for up to [`STARTUP_TIMEOUT`]), makes sure it's `hostname`, shows how
/// it came back, and returns its problems (see [`postflight_problems`]).
fn postflight(session: &mut Session, hostname: &str, printer: &mut Printer) -> Result<Vec<String>> {
    printer.line("Waiting for systemd to finish starting up");
    let state = facts::wait_until_booted(session, STARTUP_INTERVAL, Deadline::after(STARTUP_TIMEOUT), |jobs| {
        printer.progress(&format!("systemd's {}", facts::jobs_summary(jobs)));
    })?;
    let jobs = facts::jobs(session)?;
    // Not before, since a hostname from DHCP can come late in startup
    facts::ensure_hostname(session, hostname)?;
    let failed_units = facts::failed_units(session)?;
    let after = facts::systems(session)?;
    let kernel_errors = facts::kernel_errors(session)?;

    printer.line(&format!("systemd says the system is {}", printer.bold(&state)));
    if !jobs.is_empty() {
        printer.line(&format!("systemd's {}", facts::jobs_summary(&jobs)));
    }
    printer.line(&format!("Booted {} with kernel {}", printer.bold(&after.booted), printer.bold(&after.running_kernel)));
    if failed_units.is_empty() {
        printer.line("Failed units: none");
    } else {
        let units: Vec<_> = failed_units.iter().map(|unit| printer.bold(unit)).collect();
        printer.line(&format!("Failed units: {}", units.join(", ")));
    }
    if kernel_errors.trim().is_empty() {
        printer.line("Kernel errors: none");
    } else {
        printer.line(&indented_list("Kernel errors:", kernel_errors.trim_end().lines()));
    }
    Ok(postflight_problems(&after, &state, &jobs, &failed_units))
}

/// Scrubs the btrfs filesystem mounted at `mountpoint`, or waits for the
/// scrub that's already running there, showing its progress; shows how it
/// ended; and records that for next time.  Unless the latest scrub found
/// the filesystem clean less than `every_days` days ago by that record, and
/// btrfs-progs' own record agrees that it ended clean: then just says so.
/// Returns the problems: a scrub that didn't end clean, or a failure to
/// record how it went (none if all is well).  Fails if no btrfs filesystem
/// is mounted at `mountpoint`, rather than scrub the one beneath it.
fn scrub(session: &mut Session, mountpoint: &str, every_days: u32, printer: &mut Printer) -> Result<Vec<String>> {
    ensure!(btrfs::is_mounted_at(session, mountpoint)?, "no btrfs filesystem is mounted there");
    let latest = btrfs::scrub_status(session, mountpoint)?;
    if latest.is_clean()
        && let Some(ago) = btrfs::last_clean_scrub(session, &latest.uuid)?
        && ago < Duration::from_secs(u64::from(every_days) * 24 * 60 * 60)
    {
        let ago = human::seconds(ago.as_secs());
        printer.line(&format!("Not scrubbing btrfs on {}, which a scrub found clean {ago} ago (scrub_every_days is {every_days})", printer.bold(mountpoint)));
        return Ok(vec![]);
    }
    // Such as one started by a timer that came due while the machine was down
    if latest.state == ScrubState::Running {
        printer.line(&format!("Waiting for the scrub that's already running on {}", printer.bold(mountpoint)));
    } else {
        printer.line(&format!("Scrubbing btrfs on {}", printer.bold(mountpoint)));
        btrfs::start_scrub(session, mountpoint)?;
    }
    let status = btrfs::wait_for_scrub(session, mountpoint, SCRUB_INTERVAL, Deadline::after(SCRUB_TIMEOUT), |status| {
        printer.progress(&format!("btrfs on {mountpoint}: {}", status.summary()));
    })?;
    let summary = format!("btrfs on {mountpoint}: {}", status.summary());
    if status.errors.is_empty() {
        printer.line(&summary);
    } else {
        printer.alarm(&summary);
    }
    let mut problems = Vec::new();
    if !status.is_clean() {
        problems.push(summary);
    }
    // Shown and judged first, so that trouble recording it can't hide it
    if let Err(error) = btrfs::note_scrub(session, &status) {
        let problem = format!("btrfs on {mountpoint}: couldn't record how the scrub went: {error:#}");
        printer.styled_line(Red, &problem);
        problems.push(problem);
    }
    Ok(problems)
}

/// Waits for `machine` to come back from a reboot, out of boot `old_boot_id`
/// if that's known, unlocking its initrd with `password` (if any) if it
/// waits there; makes sure it's `machine`; shows how it did; brings back
/// what was in its tmux servers, if a capture of that is pending (see
/// [`resume::restore_pending`]); and scrubs those of its scrub_mounts that
/// no scrub found clean within its scrub_every_days.  Returns the problems
/// (none if all is well).
fn come_back(ssh: &Ssh, machine: &Machine, old_boot_id: Option<&str>, mut password: Option<&str>, printer: &mut Printer) -> Result<Vec<String>> {
    let deadline = Deadline::after(RETURN_TIMEOUT);
    let target        = machine.target();
    let initrd_target = machine.initrd_target();
    printer.line(&match password {
        Some(_) => format!("Waiting for {target}, or for the initrd at {initrd_target}"),
        None => format!("Waiting for {target}"),
    });
    // Unlocks the initrd at most once, since its asking again would mean
    // that the password didn't work.
    let mut session = loop {
        match wait_for_return(ssh, machine, old_boot_id, password, deadline, |error| show_last_try(printer, error))? {
            Found::Back(session) => break session,
            Found::Unlocked(prompts) => {
                for prompt in prompts {
                    printer.line(&format!("Answered {}", printer.bold(format!("{prompt:?}"))));
                }
                printer.line(&format!("Waiting for {target}"));
                password = None;
            }
        }
    };
    let mut problems = postflight(&mut session, &machine.hostname, printer)?;
    // Before the scrubs, which can take hours
    match resume::restore_pending(&mut session, machine, printer) {
        Ok(found) => problems.extend(found.unwrap_or_default()),
        Err(error) => {
            let problem = format!("couldn't bring tmux back: {error:#}");
            printer.styled_line(Red, &problem);
            problems.push(problem);
        }
    }

    for mountpoint in &machine.scrub_mounts {
        match scrub(&mut session, mountpoint, machine.scrub_every_days, printer) {
            Ok(found) => problems.extend(found),
            Err(error) => {
                let problem = format!("btrfs on {mountpoint}: couldn't scrub: {error:#}");
                printer.styled_line(Red, &problem);
                problems.push(problem);
            }
        }
    }
    Ok(problems)
}

/// Tells the user that `hostname` is `how` ("back" or "down"), and its
/// `problems` (if any).
fn show_done(hostname: &str, how: &str, problems: &[String], printer: &mut Printer) {
    if problems.is_empty() {
        printer.line(&format!("{hostname} is {how}, and all is well"));
    } else {
        printer.styled_line(Red, &indented_list(&format!("{hostname} is {how}, but:"), problems));
    }
}

/// Bounces `machine`, telling the user about it with `printer`: checks that
/// it's okay to reboot; says whether a nixos-rebuild would change it (if its
/// check_rebuild is on), warning if so or if that couldn't be evaluated; if
/// it has a LUKS device beneath /, gets the password from `password` and
/// tests it; stops its stop_services, checks again, apart from load and
/// network traffic, and saves what's in its tmux servers (see
/// [`stop_and_check_again`], which lists the units that it leaves stopped
/// if it goes no further); reboots it; answers its initrd's password
/// prompt; waits for it to come back; shows how it did; brings tmux back;
/// and scrubs its scrub_mounts, unless a scrub found them clean lately (see
/// [`come_back`]).  Problems along the way are collected for the end.
///
/// Errors say whether they happened before or after asking the machine to
/// reboot; after, it may be down, e.g. waiting at its initrd.
pub fn bounce(ssh: &Ssh, machine: &Machine, password: impl FnOnce() -> Result<String>, printer: &mut Printer) -> Result<Outcome> {
    let hostname = &machine.hostname;
    let not_rebooted = || format!("didn't reboot {hostname}");
    let (mut session, facts) = match check(ssh, machine, Down::Reboot, printer).with_context(not_rebooted)? {
        Ok(okay) => okay,
        Err(blockers) => return Ok(Outcome::NotOkay(blockers)),
    };
    let systems = &facts.systems;
    printer.line(&format!("{hostname} is okay to reboot, into {} with kernel {}", printer.bold(&systems.default), printer.bold(&systems.default_kernel)));
    if machine.check_rebuild {
        printer.progress(&format!("Evaluating {hostname}'s configuration"));
        match facts::rebuild(&mut session, &systems.default).trouble(&systems.default) {
            Some(trouble) => printer.styled_line(Bold, &format!("{hostname}: {}", trouble.replace('\n', "\n    "))),
            None => printer.line(&format!("{hostname}: nixos-rebuild wouldn't change the system")),
        }
    }
    let password = password_for_initrd(ssh, machine, &mut session, &facts, password, printer).with_context(not_rebooted)?;
    let (facts, mut problems) = match stop_and_check_again(ssh, machine, &mut session, Down::Reboot, password.is_some().then_some(facts.systems.default.as_str()), printer).with_context(not_rebooted)? {
        Ok(stopped) => stopped,
        Err(blockers) => return Ok(Outcome::NotOkay(blockers)),
    };
    printer.line(&format!("Asking {hostname} to reboot"));
    // Which may have worked even if it failed, e.g. by hanging
    reboot::ask(session, Down::Reboot).with_context(|| format!("failed to ask {hostname} to reboot (if it's rebooting anyway, `reboop catch {hostname}` takes it from there)"))?;
    // So that the first try doesn't log in to the old boot on its way down,
    // which costs a key touch for some.
    sleep(RETRY_INTERVAL);

    let came_back = come_back(ssh, machine, Some(&facts.boot_id), password.as_deref(), printer);
    problems.extend(came_back.with_context(|| format!("after asking {hostname} to reboot (`reboop catch {hostname}` takes it from there)"))?);
    show_done(hostname, "back", &problems, printer);
    Ok(Outcome::Done(problems))
}

/// Catches `machine` on its way back up from a reboot that wasn't a bounce,
/// or whose bounce was cut short: waits for it, unlocking its initrd with
/// `password` (if any) if it waits there; makes sure it's `machine`; shows
/// how it came back; brings back what was in its tmux servers, if a capture
/// of that is pending; and scrubs its scrub_mounts, unless a scrub found
/// them clean lately (see [`come_back`]).  If it's up, that's taken to be
/// the boot it came back in.  Returns the problems (none if all is well).
pub fn catch(ssh: &Ssh, machine: &Machine, password: Option<&str>, printer: &mut Printer) -> Result<Vec<String>> {
    let hostname = &machine.hostname;
    if password.is_none() {
        printer.line(&format!("There's no stored LUKS password for {hostname}, so its initrd won't be unlocked"));
    }
    let problems = come_back(ssh, machine, None, password, printer)?;
    show_done(hostname, "back", &problems, printer);
    Ok(problems)
}

/// Waits for `machine` to stop accepting SSH, as it does on its way down,
/// after being asked to shut down.  Tries once per [`RETRY_INTERVAL`] until
/// `deadline`, passing each try that found it up to `on_retry`.
fn wait_for_down(ssh: &Ssh, machine: &Machine, deadline: Deadline, on_retry: impl FnMut(&anyhow::Error)) -> Result<()> {
    let target = machine.target();
    let attempt = |deadline: Deadline| -> Result<()> {
        let mut session = match Session::open(ssh, &target, deadline.at_most(OPEN_TIMEOUT).remaining()) {
            Ok(session) => session,
            // Only ssh's finding no server there shows that it's down: not
            // a server's refusing us (as when a key isn't touched), nor our
            // giving up on ssh.
            Err(error) if is_unreachable(&error.root_cause().to_string()) => {
                debug!("{target} is down: {error:#}");
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        match facts::system_state(&mut session)?.as_str() {
            "stopping" => bail!("it's shutting down"),
            state => bail!("it's up: systemd says the system is {state}"),
        }
    };
    retry(deadline, RETRY_INTERVAL, attempt, on_retry).with_context(|| format!("{} didn't go down", machine.hostname))
}

/// Shuts `machine` down, telling the user about it with `printer`: checks
/// that it's okay to shut down; stops its stop_services, checks again, apart
/// from load and network traffic, and saves what's in its tmux servers for
/// `reboop catch` to bring back (see [`stop_and_check_again`], which lists
/// the units that it leaves stopped if it goes no further); powers it off;
/// and waits for it to stop accepting SSH, which is as much of its going
/// down as can be seen.  Problems along the way are collected for the end.
///
/// Errors say whether they happened before or after asking the machine to
/// shut down.
pub fn stop(ssh: &Ssh, machine: &Machine, printer: &mut Printer) -> Result<Outcome> {
    let hostname = &machine.hostname;
    let not_stopped = || format!("didn't shut down {hostname}");
    let (mut session, facts) = match check(ssh, machine, Down::Shutdown, printer).with_context(not_stopped)? {
        Ok(okay) => okay,
        Err(blockers) => return Ok(Outcome::NotOkay(blockers)),
    };
    let systems = &facts.systems;
    printer.line(&format!("{hostname} is okay to shut down, and will boot {} with kernel {} next time", printer.bold(&systems.default), printer.bold(&systems.default_kernel)));
    let (_, problems) = match stop_and_check_again(ssh, machine, &mut session, Down::Shutdown, None, printer).with_context(not_stopped)? {
        Ok(stopped) => stopped,
        Err(blockers) => return Ok(Outcome::NotOkay(blockers)),
    };
    printer.line(&format!("Asking {hostname} to shut down"));
    reboot::ask(session, Down::Shutdown).with_context(|| format!("failed to ask {hostname} to shut down"))?;
    // So that the first try doesn't log in to the machine on its way down,
    // which costs a key touch for some.
    sleep(RETRY_INTERVAL);

    printer.line(&format!("Waiting for {} to stop accepting SSH", machine.target()));
    wait_for_down(ssh, machine, Deadline::after(SHUTDOWN_TIMEOUT), |error| show_last_try(printer, error))
        .with_context(|| format!("after asking {hostname} to shut down"))?;
    show_done(hostname, "down", &problems, printer);
    Ok(Outcome::Done(problems))
}

/// Bounces the configured machine `hostname` (see [`bounce`]), in color if
/// `color`.  Returns the exit status (see [`Outcome::exit_status`]).
pub fn run(hostname: &str, color: bool) -> Result<u8> {
    let machines = config::load(&config::config_dir()?)?;
    let machine = config::find(&machines, hostname)?;
    let password = || passwords::load(&config::passwords_dir()?, hostname, &passwords::master_key(&machine.luks_signing_key)?);
    Ok(Printer::with_stdout(color, |printer| bounce(&Ssh::default(), machine, password, printer))?.exit_status())
}

/// Shuts down the configured machine `hostname` (see [`stop`]), in color if
/// `color`.  Returns the exit status (see [`Outcome::exit_status`]).
pub fn run_stop(hostname: &str, color: bool) -> Result<u8> {
    let machines = config::load(&config::config_dir()?)?;
    let machine = config::find(&machines, hostname)?;
    Ok(Printer::with_stdout(color, |printer| stop(&Ssh::default(), machine, printer))?.exit_status())
}

/// Catches the configured machine `hostname` (see [`catch`]), with its
/// stored LUKS password if it has one, in color if `color`.  Returns the
/// exit status: 0 if it came back fine, or 1 if it came back with problems.
pub fn run_catch(hostname: &str, color: bool) -> Result<u8> {
    let machines = config::load(&config::config_dir()?)?;
    let machine = config::find(&machines, hostname)?;
    let dir = config::passwords_dir()?;
    let file = passwords::password_file(&dir, hostname)?;
    let load = || passwords::load(&dir, hostname, &passwords::master_key(&machine.luks_signing_key)?);
    let password = if file.try_exists().with_context(|| format!("failed to check for {}", file.display()))? {
        Some(load().context("couldn't get the stored LUKS password")?)
    } else {
        None
    };
    let problems = Printer::with_stdout(color, |printer| catch(&Ssh::default(), machine, password.as_deref(), printer))?;
    Ok(if problems.is_empty() { 0 } else { 1 })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preflight::idle_facts;
    use crate::printer::printed;

    #[test]
    fn shows_why_the_last_try_failed() {
        let stderr = "Warning: Permanently added '10.0.0.5' (ED25519) to the list of known hosts.\r\nConnection refused\n";
        let text = printed(false, Some(|| 80), None, |printer| {
            show_last_try(printer, &anyhow::anyhow!(stderr).context("failed to open a session to one"));
            show_last_try(printer, &anyhow::anyhow!(" \n").context("failed to open a session to one"));
        });
        assert_eq!(text, "\rLatest try: Connection refused\rLatest try: failed to open a session to one\n");
    }

    #[test]
    fn finds_postflight_problems() {
        let systems = idle_facts().systems;
        assert_eq!(postflight_problems(&systems, "running", &[], &[]), Vec::<String>::new());
        let booted_older = Systems { booted: "/nix/store/bbb-nixos-system-one-26.05".into(), running_kernel: "6.18.53".into(), ..systems.clone() };
        assert_eq!(
            postflight_problems(&booted_older, "degraded", &[], &["a.service".into(), "b.service".into()]),
            [
                "failed units: a.service, b.service",
                "booted /nix/store/bbb-nixos-system-one-26.05, not /nix/store/aaa-nixos-system-one-26.05",
                "booted kernel 6.18.53, not 6.18.54",
            ]
        );
        assert_eq!(postflight_problems(&systems, "maintenance", &[], &[]), ["systemd says the system is maintenance"]);
        let jobs = [
            Job { id: 1, unit: "multi-user.target".into(), job_type: "start".into(), state: "waiting".into() },
            Job { id: 2, unit: "acme-order-renew-example.com.service".into(), job_type: "start".into(), state: "running".into() },
        ];
        assert_eq!(
            postflight_problems(&systems, "starting", &jobs, &[]),
            ["systemd hadn't finished starting up after 3m 0s, with waiting jobs: 1; running jobs: start acme-order-renew-example.com.service"]
        );
        // Jobs while it's running, like a timer's, aren't a problem.
        assert_eq!(postflight_problems(&systems, "running", &jobs, &[]), Vec::<String>::new());
    }
}
