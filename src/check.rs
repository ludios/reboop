//! `reboop check`: whether machines are okay to reboot, why they need one,
//! and the facts behind the answers.

use crate::btrfs::{Device, ScrubState};
use crate::config::{self, Ecc, Machine, TmuxPolicy};
use crate::cpu::{self, Cpu};
use crate::edac::{self, Edac};
use crate::facts::{self, Inhibitor, Rebuild};
use crate::human::{self, Align::{Center, Left, Right}, Cell, Style, Style::{Bold, Green, Plain, Red, Yellow}};
use crate::preflight::{self, DiskFacts, Facts};
use crate::printer::LiveText;
use crate::processes::{self, Activity};
use crate::ram::{self, Ram};
use crate::resume::{self, Capture, Purpose};
use crate::smart::Smart;
use crate::ssh::{OPEN_TIMEOUT, Session, Ssh};
use crate::tmux::{self, Running};
use anyhow::{Result, ensure};
use jiff::tz::TimeZone;
use serde::Serialize;
use std::collections::BTreeSet;
use std::io;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};
use tracing::warn;

/// The facts about a machine, the reasons not to reboot it (none if it's
/// okay), and whether a nixos-rebuild would change it (if its check_rebuild
/// is on), or why it couldn't be checked.
type Outcome = Result<(Facts, Vec<String>, Option<Rebuild>)>;

/// How far the check of a machine has got.
enum Progress {
    /// Its facts aren't in yet.
    Gathering,
    /// Its facts and the reasons not to reboot it are in, and the rest of
    /// the check is under way: saving what's in its tmux servers, and then,
    /// if its check_rebuild is on, evaluating whether a nixos-rebuild would
    /// change it.
    Finishing(Facts, Vec<String>),
    /// It's done, as [`Outcome`] says.
    Done(Outcome),
}

impl Progress {
    /// The facts, if they're in.
    fn facts(&self) -> Option<&Facts> {
        match self {
            Progress::Finishing(facts, _) | Progress::Done(Ok((facts, ..))) => Some(facts),
            Progress::Gathering | Progress::Done(Err(_)) => None,
        }
    }

    /// The outcome of a check that's done.
    fn into_outcome(self) -> Outcome {
        let Progress::Done(outcome) = self else { panic!("the check isn't done") };
        outcome
    }
}

/// News about the check of a machine.
enum Update {
    /// How far it has got now.
    Progress(Progress),
    /// Something that went wrong without spoiling the check, to tell the user.
    Warning(String),
}

/// Checks `machine` over `ssh` (see [`Outcome`]), with its CPU, its total
/// usable RAM, where the rest of its installed RAM goes, what EDAC says
/// about the RAM, and the kind of VM it is (if any), and saves what's in its
/// tmux servers on it, for after a crash.  Tells `report` the facts as soon
/// as they're in, and a warning for each of those five that it fails to
/// read, and if it fails to save.
fn check_machine(ssh: &Ssh, machine: &Machine, report: &impl Fn(Update)) -> Outcome {
    let mut session = Session::open(ssh, &machine.target(), OPEN_TIMEOUT)?;
    let mut facts = preflight::gather(&mut session, &machine.hostname)?;
    // Which aren't worth losing the facts over, as they don't keep the machine from rebooting
    let warn = |what: &str, error: &anyhow::Error| report(Update::Warning(format!("couldn't read {what} on {}: {error:#}", machine.hostname)));
    facts.cpu = cpu::read(&mut session).inspect_err(|error| warn("the CPU", error)).ok();
    facts.mem_total_bytes = facts::mem_total_bytes(&mut session).inspect_err(|error| warn("/proc/meminfo's MemTotal", error)).ok();
    if let Some(usable) = facts.mem_total_bytes {
        facts.ram = ram::read(&mut session, usable).inspect_err(|error| warn("where the RAM goes", error)).ok();
    }
    facts.edac = edac::read(&mut session).inspect_err(|error| warn("what EDAC says about the RAM", error)).ok();
    facts.virtualization = facts::virtualization(&mut session).inspect_err(|error| warn("what systemd-detect-virt says", error)).ok();
    let blockers = preflight::blockers(machine, &facts);
    report(Update::Progress(Progress::Finishing(facts.clone(), blockers.clone())));
    // A record of what was in tmux, for after a crash (see resume::DIR),
    // which isn't worth losing the facts over if it can't be written
    if let Err(error) = resume::save(&mut session, &Capture::new(Purpose::Check, &facts.boot_id, facts.tmux.clone()), false) {
        report(Update::Warning(format!("couldn't save what's in tmux on {}: {error:#}", machine.hostname)));
    }
    // After the facts, which the evaluation would skew, e.g. the load
    let rebuild = machine.check_rebuild.then(|| facts::rebuild(&mut session, &facts.systems.default));
    Ok((facts, blockers, rebuild))
}

/// How often a spinner turns, and at most how often the table showing it is
/// redrawn.
const SPIN: Duration = Duration::from_millis(100);

/// What a spinner shows, one after the other.
const SPINNER: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// Checks `machines` at the same time (see [`check_machine`]).  Calls
/// `update` with each machine's index in `machines` and each [`Update`]
/// about it, in the order of the updates about each machine, the last
/// being the [`Progress::Done`]; and with `None` whenever [`SPIN`] goes by
/// without an update.  Returns once every check is done.
fn check_all(machines: &[&Machine], mut update: impl FnMut(Option<(usize, Update)>)) {
    let ssh = &Ssh::default();
    thread::scope(|scope| {
        let (sender, receiver) = mpsc::channel();
        let threads: Vec<_> = machines
            .iter()
            .enumerate()
            .map(|(index, &machine)| {
                let sender = sender.clone();
                scope.spawn(move || {
                    let report = |update| sender.send((index, update)).expect("updates are received until every check is done");
                    let outcome = check_machine(ssh, machine, &report);
                    report(Update::Progress(Progress::Done(outcome)));
                })
            })
            .collect();
        // So that the channel disconnects once every thread is done
        drop(sender);
        loop {
            match receiver.recv_timeout(SPIN) {
                Ok(message) => update(Some(message)),
                Err(RecvTimeoutError::Timeout) => update(None),
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        for thread in threads {
            thread.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        }
    });
}

const HEADER: [&str; 19] = ["MACHINE", "OKAY", "SCRUB", "NIX", "TMUX", "OTHER", "ROOT", "SMART", "LOAD", "CPU", "MODEL", "RAM (GiB)", "ECC", "NET", "REBUILD", "REBOOT", "KERNEL", "BUILT", "BOOTED"];

/// The headers centered over their columns; the rest are flush left.
const CENTERED: [&str; 2] = ["OTHER", "RAM (GiB)"];

/// Short names for the reasons in `facts` not to reboot that don't have a
/// column of their own: boot, then btrfs, processes, inhibitors and jobs, as
/// in [`preflight::blockers`].  The processes that are an [`Activity::Copy`]
/// go by the names of their programs (see [`processes::copy_program`]), each
/// name once, in alphabetical order.
fn other_reasons(facts: &Facts) -> Vec<String> {
    let mut reasons = Vec::new();
    if !preflight::boot_problems(facts).is_empty() {
        reasons.push("boot".to_string());
    }
    let operations: BTreeSet<_> = facts.btrfs.iter().map(|fs| fs.exclusive_operation.as_str()).filter(|&op| op != "none").collect();
    reasons.extend(operations.into_iter().map(|op| format!("btrfs {op}")));
    if facts.btrfs.iter().flat_map(|fs| &fs.devices).any(Device::has_trouble) {
        reasons.push("btrfs device trouble".to_string());
    }
    for (activity, busy) in &facts.busy_processes {
        match activity {
            // NIX has a column of its own.
            Activity::Nix => {}
            Activity::SwitchToConfiguration => reasons.push("switch".to_string()),
            Activity::Copy => {
                let programs: BTreeSet<_> = busy.iter().map(|process| processes::copy_program(process).expect("activity() finds a copy by its program")).collect();
                reasons.extend(programs);
            }
            _ => reasons.push(activity.to_string()),
        }
    }
    if facts.inhibitors.iter().any(Inhibitor::blocks_shutdown) {
        reasons.push("inhibitor".to_string());
    }
    if !facts.lasting_jobs.is_empty() {
        reasons.push("jobs".to_string());
    }
    reasons
}

/// The SMART cell: the disks in trouble (without /dev/), "ok" if none is
/// and every disk's SMART could be read in full, "?" if some disk's
/// couldn't, or nothing if no disk was checked (no smartctl, or no disk
/// beneath a btrfs filesystem).
fn smart_cell(facts: &Facts) -> Cell {
    let Some(disks) = facts.disks.as_deref().filter(|disks| !disks.is_empty()) else { return Plain.cell("") };
    let name = |disk: &DiskFacts| disk.disk.path.strip_prefix("/dev/").unwrap_or(&disk.disk.path).to_string();
    let troubled: Vec<String> = disks.iter().filter(|disk| disk.smart.trouble().is_some()).map(name).collect();
    if !troubled.is_empty() {
        Red.cell(troubled.join(","))
    } else if disks.iter().any(|disk| matches!(disk.smart, Smart::Read { incomplete: Some(_), .. })) {
        Plain.cell("?")
    } else {
        Green.cell("ok")
    }
}

/// The ECC cell: "?" if what EDAC says (`edac`) couldn't be read; if the
/// memory controllers counted errors, how many, in yellow (e.g. "1 UE,3
/// CE": uncorrected and corrected); otherwise "host", in green, if the
/// machine's ecc `setting` is [`Ecc::Host`] and `in_vm` (systemd-detect-virt
/// said that the machine is a VM); otherwise whether the RAM uses ECC, as
/// [`Edac::ecc`] says: "yes", in green, or "no", in yellow.  Where that
/// doesn't say, the cell has "no", in yellow, if `setting` is [`Ecc::No`]
/// and EDAC doesn't say of any DIMM whether it corrects errors; otherwise
/// nothing if EDAC didn't find any DIMM with a mode (as when Linux hasn't
/// registered an EDAC memory controller), or else "?".
fn ecc_cell(edac: Option<&Edac>, setting: Option<Ecc>, in_vm: bool) -> Cell {
    let Some(edac) = edac else { return Plain.cell("?") };
    let mut errors = Vec::new();
    if edac.uncorrected_errors > 0 {
        errors.push(format!("{} UE", edac.uncorrected_errors));
    }
    if edac.corrected_errors > 0 {
        errors.push(format!("{} CE", edac.corrected_errors));
    }
    if !errors.is_empty() {
        return Yellow.cell(errors.join(","));
    }
    if setting == Some(Ecc::Host) && in_vm {
        return Green.cell("host");
    }
    match edac.ecc() {
        Some(true) => Green.cell("yes"),
        Some(false) => Yellow.cell("no"),
        None if setting == Some(Ecc::No) && !edac.any_mode_tells() => Yellow.cell("no"),
        None if edac.dimm_modes.is_empty() => Plain.cell(""),
        None => Plain.cell("?"),
    }
}

/// The TMUX cell: nothing if the machine has no tmux server; with `tmux`
/// block, how many servers it has, in red, as they block a reboot; with
/// resume, "?" in red if a server couldn't be listed, which blocks a
/// reboot, else how many panes are running something, in red if any of
/// that blocks a reboot, else in green.
fn tmux_cell(machine: &Machine, facts: &Facts) -> Cell {
    if facts.tmux.is_empty() {
        return Plain.cell("");
    }
    let cell = match machine.tmux {
        TmuxPolicy::Block => Red.cell(facts.tmux.len().to_string()),
        TmuxPolicy::Resume if facts.tmux.iter().any(|server| server.error.is_some()) => Red.cell("?"),
        TmuxPolicy::Resume => {
            let running = facts.tmux.iter().flat_map(|server| server.panes()).filter(|(_, pane)| pane.running != Running::Idle).count();
            let blocks = !tmux::blockers(machine.tmux, &machine.resumable_commands, &facts.tmux).is_empty();
            (if blocks { Red } else { Green }).cell(running.to_string())
        }
    };
    cell.aligned(Right)
}

/// The table row about `machine`, in the order of [`HEADER`]: the facts
/// that decide whether to reboot it, red where they block a reboot, its
/// CPU's cores and model (see [`Cpu::short_model`]; "?" if they weren't
/// read), where its RAM goes (`ram`, which is its cell from
/// [`ram_cells`]), whether the RAM uses ECC (see [`ecc_cell`]), whether a
/// nixos-rebuild would change it ("ok" if not, "stale" if so, "?" if that
/// couldn't be evaluated, or nothing if it wasn't checked), why it needs a
/// reboot (if it does), the kernel it runs (and the system profile's
/// kernel, if different, shortened as in [`human::version_change`]), and
/// when the running kernel was built and booted, in `zone`.  Where
/// `progress` says the check isn't done, `spinner` stands in for what's
/// yet to come: in the OKAY cell of a row with only the hostname before
/// the facts are in, and after that, if `machine`'s check_rebuild is on, in
/// the REBUILD cell until the evaluation ends.  If `progress` says that
/// `machine` couldn't be checked, the row has only the hostname and
/// "error", in yellow.
fn table_row(machine: &Machine, progress: &Progress, ram: Cell, spinner: char, zone: &TimeZone) -> Vec<Cell> {
    let short_row = |okay: Cell| {
        let mut row = vec![Plain.cell(machine.hostname.clone()), okay];
        row.resize(HEADER.len(), Plain.cell(""));
        row
    };
    let (facts, blockers, rebuild) = match progress {
        Progress::Gathering => return short_row(Plain.cell(spinner)),
        Progress::Done(Err(_)) => return short_row(Yellow.cell("error")),
        Progress::Finishing(facts, blockers) => (facts, blockers, if machine.check_rebuild { Plain.cell(spinner) } else { Plain.cell("") }),
        Progress::Done(Ok((facts, blockers, rebuild))) => (facts, blockers, match rebuild {
            Some(Rebuild::Fresh { .. }) => Green.cell("ok"),
            Some(Rebuild::Stale { .. }) => Plain.cell("stale"),
            Some(Rebuild::Failed { .. }) => Plain.cell("?"),
            None => Plain.cell(""),
        }),
    };
    let list = |style: Style, items: Vec<&str>| if items.is_empty() { Plain.cell("") } else { style.cell(items.join(",")) };
    let scrubbing = facts.btrfs.iter().filter(|fs| fs.scrub.state == ScrubState::Running).map(|fs| fs.filesystem.mountpoint.as_str());
    let nix = facts.busy_processes.get(&Activity::Nix).map_or(Plain.cell(""), |processes| Red.cell(processes.len().to_string())).aligned(Right);
    let number = |over_limit: bool, text: String| (if over_limit { Red } else { Green }).cell(text).aligned(Right);
    let cpu = facts.cpu.as_ref();
    let in_vm = facts.virtualization.as_deref().is_some_and(|kind| kind != "none");
    let systems = &facts.systems;
    let reboot_reasons = systems.reboot_reasons();
    vec![
        Plain.cell(machine.hostname.clone()),
        if blockers.is_empty() { Green.cell("yes") } else { Red.cell("no") },
        list(Red, scrubbing.collect()),
        nix,
        tmux_cell(machine, facts),
        list(Red, other_reasons(facts).iter().map(String::as_str).collect()),
        number(preflight::root_full(machine, facts), format!("{}%", facts.root_used_percent)),
        smart_cell(facts),
        number(preflight::load_over_limit(machine, facts), format!("{:.2}", facts.load_average_1min)),
        Plain.cell(cpu.map_or("?".to_string(), |cpu| cpu.cores.to_string())).aligned(Right),
        Plain.cell(cpu.map_or("?".to_string(), Cpu::short_model)),
        ram,
        ecc_cell(facts.edac.as_ref(), machine.ecc, in_vm),
        number(preflight::network_over_limit(machine, facts), format!("{:.2}", facts.network_bytes_per_sec / 1e6)),
        rebuild,
        list(Plain, reboot_reasons.iter().map(String::as_str).collect()),
        Plain.cell(human::version_change(&systems.running_kernel, &systems.default_kernel)),
        systems.running_kernel_built_at.map_or(Plain.cell("?"), |time| human::minute(time, zone)),
        human::minute(facts.booted_at, zone),
    ]
}

/// The RAM (GiB) cell of each machine, in the order of `facts`, which has
/// each machine's facts (`None` if they aren't in).  A cell has the
/// installed RAM, and what the integrated GPU, the firmware and Linux each
/// keep of it (see [`Ram`]), like "64 - 1 - 0.4 - 1.2"; the rest is the
/// total usable RAM.  Each of the four numbers lines up with the same number
/// in the other cells, as if it had a column of its own.  The cell of a
/// machine whose split wasn't read is like "? = 61.4", with its total usable
/// RAM, or "?" if that wasn't read either; without facts, it's empty.
fn ram_cells(facts: &[Option<&Facts>]) -> Vec<Cell> {
    let rams: Vec<&Ram> = facts.iter().filter_map(|facts| facts.and_then(|facts| facts.ram.as_ref())).collect();
    let column = |part: fn(&Ram) -> u64| human::gibibytes_column(&rams.iter().map(|&ram| part(ram)).collect::<Vec<_>>());
    let columns = [column(|ram| ram.installed_bytes), column(|ram| ram.gfx_bytes), column(|ram| ram.firmware_bytes), column(|ram| ram.kernel_bytes)];
    let mut splits = (0..rams.len()).map(|row| columns.each_ref().map(|column| column[row].as_str()).join(" - "));
    let mut cells = Vec::new();
    for facts in facts {
        let text = match facts {
            None => String::new(),
            Some(Facts { ram: Some(_), .. }) => splits.next().expect("a split for each RAM that was read"),
            Some(Facts { mem_total_bytes: Some(usable), .. }) => format!("? = {}", human::gibibytes_column(&[*usable])[0]),
            Some(_) => "?".to_string(),
        };
        cells.push(Plain.cell(text));
    }
    cells
}

/// A table with a row per machine, checked as far as its [`Progress`]
/// says (see [`table_row`] for `spinner`), styled if `color`, with times in
/// `zone`.
fn table(checks: &[(&Machine, Progress)], spinner: char, color: bool, zone: &TimeZone) -> String {
    let facts: Vec<Option<&Facts>> = checks.iter().map(|(_, progress)| progress.facts()).collect();
    let mut rows = vec![Vec::from(HEADER.map(|title| Bold.cell(title).aligned(if CENTERED.contains(&title) { Center } else { Left })))];
    rows.extend(checks.iter().zip(ram_cells(&facts)).map(|((machine, progress), ram)| table_row(machine, progress, ram, spinner, zone)));
    human::table(&rows, color).join("\n") + "\n"
}

/// The messages to go below the table about each machine: the error, if
/// it couldn't be checked; otherwise each reason not to reboot it, and
/// what a nixos-rebuild would change or why its configuration couldn't be
/// evaluated.  The first line of each message starts with the
/// machine's hostname, and the message's further lines are indented.  A
/// blank line comes before each machine's messages.
fn details(outcomes: &[(&Machine, Outcome)]) -> String {
    let mut text = String::new();
    for (machine, outcome) in outcomes {
        let lines: Vec<String> = match outcome {
            Ok((facts, blockers, rebuild)) => blockers.iter().cloned().chain(rebuild.as_ref().and_then(|rebuild| rebuild.trouble(&facts.systems.default))).collect(),
            Err(error) => vec![format!("{error:#}")],
        };
        if !lines.is_empty() {
            text.push('\n');
            for line in lines {
                text.push_str(&format!("{}: {}\n", machine.hostname, line.replace('\n', "\n    ")));
            }
        }
    }
    text
}

/// The JSON about a machine: its facts, the reasons not to reboot it
/// (`blockers`, empty if it's okay), why it needs a reboot
/// (`reboot_reasons`, empty if it doesn't) and whether a nixos-rebuild would
/// change it (`rebuild`, null if not checked), or why it couldn't be checked.
#[derive(Serialize)]
#[serde(untagged)]
enum JsonReport<'a> {
    Checked {
        machine: &'a str,
        okay_to_reboot: bool,
        blockers: &'a [String],
        needs_reboot: bool,
        reboot_reasons: Vec<String>,
        rebuild: Option<&'a Rebuild>,
        facts: &'a Facts,
    },
    /// `okay_to_reboot` is always false.
    Failed { machine: &'a str, okay_to_reboot: bool, error: String },
}

fn json_report<'a>(machine: &'a Machine, outcome: &'a Outcome) -> JsonReport<'a> {
    let machine = &machine.hostname;
    match outcome {
        Ok((facts, blockers, rebuild)) => {
            let reboot_reasons = facts.systems.reboot_reasons();
            let needs_reboot = !reboot_reasons.is_empty();
            JsonReport::Checked { machine, okay_to_reboot: blockers.is_empty(), blockers, needs_reboot, reboot_reasons, rebuild: rebuild.as_ref(), facts }
        }
        Err(error) => JsonReport::Failed { machine, okay_to_reboot: false, error: format!("{error:#}") },
    }
}

/// 0 if every machine is okay to reboot, 2 if some aren't, or 1 if some
/// couldn't be checked.
fn exit_status(outcomes: &[(&Machine, Outcome)]) -> u8 {
    if outcomes.iter().any(|(_, outcome)| outcome.is_err()) {
        1
    } else if outcomes.iter().any(|(_, outcome)| matches!(outcome, Ok((_, blockers, _)) if !blockers.is_empty())) {
        2
    } else {
        0
    }
}

/// The machines called `hostnames` (each once, in order of first mention),
/// or all of `machines` if none are.
fn select<'a>(machines: &'a [Machine], hostnames: &[String]) -> Result<Vec<&'a Machine>> {
    if hostnames.is_empty() {
        ensure!(!machines.is_empty(), "no machines are configured");
        return Ok(machines.iter().collect());
    }
    let mut selected: Vec<&Machine> = Vec::new();
    for hostname in hostnames {
        let machine = config::find(machines, hostname)?;
        if !selected.iter().any(|&chosen| std::ptr::eq(chosen, machine)) {
            selected.push(machine);
        }
    }
    Ok(selected)
}

/// Checks the configured machines called `hostnames` (all of them if
/// empty) at the same time, and prints a table about them (styled if
/// `color`, with times in the local time zone), or JSON if `json`.  On a
/// terminal that can move the cursor, the table is shown from the start and
/// redrawn as the checks go, with a spinner in what's yet to come, except
/// while it's too tall for the terminal.  Below the table, if `verbose` or
/// if `hostnames` isn't empty, prints the [`details`].  Returns the exit status: see [`exit_status`].
pub fn run(hostnames: &[String], json: bool, verbose: bool, color: bool) -> Result<u8> {
    let machines = config::load(&config::config_dir()?)?;
    let machines = select(&machines, hostnames)?;
    let zone = TimeZone::system();
    let mut stdout = io::stdout();
    let mut live = if json { None } else { LiveText::on_stdout(&mut stdout) };
    let mut checks: Vec<(&Machine, Progress)> = machines.iter().map(|&machine| (machine, Progress::Gathering)).collect();
    let start = Instant::now();
    let mut drawn_at: Option<Instant> = None;
    check_all(&machines, |update| {
        match update {
            Some((index, Update::Progress(progress))) => checks[index].1 = progress,
            Some((_, Update::Warning(warning))) => {
                // Above the live table, which is drawn again below it
                if let Some(live) = &mut live {
                    live.draw("");
                    drawn_at = None;
                }
                warn!("{warning}");
            }
            None => {}
        }
        // Updates that come sooner are drawn with the next one, or after
        // SPIN without one.
        if let Some(live) = &mut live
            && drawn_at.is_none_or(|at| at.elapsed() >= SPIN)
        {
            let turns = start.elapsed().as_millis() / SPIN.as_millis();
            let spinner = SPINNER[(turns % SPINNER.len() as u128) as usize];
            live.draw(&table(&checks, spinner, color, &zone));
            drawn_at = Some(Instant::now());
        }
    });

    if !json {
        let table = table(&checks, SPINNER[0], color, &zone);
        match live {
            Some(live) => live.finish(&table),
            None => print!("{table}"),
        }
    }
    let outcomes: Vec<(&Machine, Outcome)> = checks.into_iter().map(|(machine, progress)| (machine, progress.into_outcome())).collect();
    if json {
        let reports: Vec<_> = outcomes.iter().map(|(machine, outcome)| json_report(machine, outcome)).collect();
        println!("{}", serde_json::to_string_pretty(&reports)?);
    } else if verbose || !hostnames.is_empty() {
        print!("{}", details(&outcomes));
    }
    Ok(exit_status(&outcomes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facts::Job;
    use crate::preflight::{idle_facts, test_machine};
    use crate::processes::Process;
    use crate::smart::Disk;
    use anyhow::anyhow;
    use serde_json::{Value, json};
    use std::collections::BTreeMap;

    /// The outcome of checking [`test_machine`] while each column that can
    /// block a reboot has something that does, as do most of the reasons in
    /// OTHER, ECC has found errors, and a nixos-rebuild would change it.
    fn blocked_outcome() -> Outcome {
        let mut facts = idle_facts();
        facts.systems.default_kernel = "6.18.55".into();
        facts.systems.default_parts.kernel = "/nix/store/bbb-linux-6.18.55".into();
        facts.systems.default_parts.systemd = "/nix/store/bbb-systemd-260.5".into();
        facts.systems.running_kernel_built_at = None;
        facts.btrfs[0].exclusive_operation = "balance".into();
        facts.btrfs[0].scrub.state = ScrubState::Running;
        facts.btrfs[0].scrub.seconds_left = Some(210);
        facts.btrfs[0].scrub.scrubbed_bytes = 500_000;
        facts.btrfs[0].devices[0].missing = true;
        facts.disks.as_mut().unwrap()[0].smart = Smart::Read { passed: Some(false), warnings: BTreeMap::from([("Reallocated_Sector_Ct".into(), 5)]), incomplete: None };
        facts.tmux.push(tmux::tests::test_server());
        let builder = Process { pid: 1238, ppid: 1, user: "nixbld1".into(), args: "bash -e /nix/store/abc-default-builder.sh".into() };
        facts.busy_processes.insert(Activity::Nix, vec![builder]);
        let switch = Process { pid: 1236, ppid: 1, user: "root".into(), args: "/run/current-system/bin/switch-to-configuration boot".into() };
        facts.busy_processes.insert(Activity::SwitchToConfiguration, vec![switch]);
        let rsync = Process { pid: 1237, ppid: 1, user: "root".into(), args: "rsync -a /data /backup".into() };
        facts.busy_processes.insert(Activity::Copy, vec![rsync]);
        let reencrypt = Process { pid: 1235, ppid: 1, user: "root".into(), args: "cryptsetup reencrypt /dev/sda2".into() };
        facts.busy_processes.insert(Activity::Cryptsetup, vec![reencrypt]);
        facts.network_bytes_per_sec = 12_500_000.0;
        facts.load_average_1min = 12.5;
        facts.root_used_percent = 98;
        facts.cpu = Some(Cpu { cores: 4, model: "Intel(R) Core(TM) i5-6500 CPU @ 3.20GHz".into() });
        // Other widths than in the other rows, to show that the numbers line up
        facts.mem_total_bytes = Some(7_624_320 << 10);
        facts.ram = Some(Ram { installed_bytes: 8 << 30, gfx_bytes: 512 << 20, firmware_bytes: 40_000 << 10, kernel_bytes: 200_000 << 10 });
        let crawl = Inhibitor {
            what: "shutdown".into(),
            who: "crawl".into(),
            why: "archiving".into(),
            mode: "block".into(),
            pid: 42,
            uid: 1000,
            user: "at".into(),
        };
        facts.inhibitors.push(crawl);
        facts.lasting_jobs.push(Job { id: 361, unit: "nixos-upgrade.service".into(), job_type: "start".into(), state: "running".into() });
        let edac = facts.edac.as_mut().unwrap();
        edac.corrected_errors = 3;
        edac.uncorrected_errors = 1;
        let blockers = preflight::blockers(&test_machine(), &facts);
        let rebuild = Rebuild::Stale { toplevel: "/nix/store/ccc-nixos-system-one-26.05".into(), nix_path: "nixpkgs=/var/nixpkgs".into() };
        Ok((facts, blockers, Some(rebuild)))
    }

    /// The outcome of checking an idle machine, given whether a nixos-rebuild
    /// would change it.
    fn idle_outcome(rebuild: Option<Rebuild>) -> Outcome {
        Ok((idle_facts(), vec![], rebuild))
    }

    #[test]
    fn tables() {
        let named = |hostname: &str| Machine { hostname: hostname.into(), ..test_machine() };
        let machines = [test_machine(), named("two"), named("three"), named("four"), Machine { ecc: Some(Ecc::Host), ..named("five") }];
        let fresh = Rebuild::Fresh { toplevel: idle_facts().systems.default, nix_path: "nixpkgs=/var/nixpkgs".into() };
        let error = "error:\n       … while evaluating the attribute 'config'\n\n       error: attribute 'boot' missing\n       at /etc/nixos/configuration.nix:3:5:";
        let failed = Rebuild::Failed { error: error.into(), nix_path: Some("nixpkgs=/var/nixpkgs".into()) };
        let mut vm_facts = idle_facts();
        vm_facts.edac = Some(Edac::default());
        vm_facts.virtualization = Some("kvm".into());
        let checks = vec![
            (&machines[0], Progress::Done(blocked_outcome())),
            (&machines[1], Progress::Done(idle_outcome(Some(fresh)))),
            (&machines[2], Progress::Done(Err(anyhow!("no route to host\nsecond line").context("failed to open a session")))),
            (&machines[3], Progress::Done(idle_outcome(Some(failed)))),
            (&machines[4], Progress::Done(Ok((vm_facts, vec![], None)))),
        ];
        assert_eq!(
            table(&checks, '⠋', false, &TimeZone::UTC),
            "MACHINE  OKAY   SCRUB  NIX  TMUX                                    OTHER                                    ROOT  SMART  LOAD   CPU  MODEL         RAM (GiB)        ECC        NET    REBUILD  REBOOT                      KERNEL         BUILT        BOOTED\n\
             one      no     /        1     1  btrfs balance,btrfs device trouble,switch,rsync,cryptsetup,inhibitor,jobs   98%  sda    12.50    4  i5-6500   8 - 0.5 - 0   - 0.2  1 UE,3 CE  12.50  stale    new kernel,rebuilt systemd  6.18.54 → .55  ?            09-30T08:27\n\
             two      yes                                                                                                  45%  ok      0.50   16  9950X3D  64 - 1   - 0.4 - 1.2  yes         0.00  ok                                   6.18.54        09-25T14:35  09-30T08:27\n\
             three    error\n\
             four     yes                                                                                                  45%  ok      0.50   16  9950X3D  64 - 1   - 0.4 - 1.2  yes         0.00  ?                                    6.18.54        09-25T14:35  09-30T08:27\n\
             five     yes                                                                                                  45%  ok      0.50   16  9950X3D  64 - 1   - 0.4 - 1.2  host        0.00                                       6.18.54        09-25T14:35  09-30T08:27\n"
        );
        let styles = |(machine, progress): &(&Machine, Progress)| table_row(machine, progress, Plain.cell(""), '⠋', &TimeZone::UTC).into_iter().map(|cell| cell.spans[0].0).collect::<Vec<_>>();
        assert_eq!(styles(&checks[0]), [Plain, Red, Red, Red, Red, Red, Red, Red, Red, Plain, Plain, Plain, Yellow, Red, Plain, Plain, Plain, Plain, Plain]);
        assert_eq!(styles(&checks[1]), [Plain, Green, Plain, Plain, Plain, Plain, Green, Green, Green, Plain, Plain, Plain, Green, Green, Green, Plain, Plain, Plain, Plain]);
        assert_eq!(styles(&checks[2])[..2], [Plain, Yellow]);
        let rebuild = HEADER.iter().position(|&title| title == "REBUILD").unwrap();
        assert_eq!(styles(&checks[3])[rebuild], Plain);
        assert!(CENTERED.iter().all(|title| HEADER.contains(title)), "a centered header isn't in HEADER");

        let outcomes: Vec<_> = checks.into_iter().map(|(machine, progress)| (machine, progress.into_outcome())).collect();
        assert_eq!(
            details(&outcomes),
            "\n\
             one: btrfs on /: scrub has 3m 30s left, 500.00 kB of 1.00 MB (50.00%) scrubbed at 100.00 kB/s, no errors found\n\
             one: btrfs on /: balance\n\
             one: btrfs on /: device 1 is missing\n\
             one: smart on /dev/sda (QEMU HARDDISK, serial QM00001): overall health FAILED, Reallocated_Sector_Ct=5\n\
             one: nix: pid 1238 (nixbld1): bash -e /nix/store/abc-default-builder.sh\n\
             one: switch-to-configuration: pid 1236 (root): /run/current-system/bin/switch-to-configuration boot\n\
             one: copy: pid 1237 (root): rsync -a /data /backup\n\
             one: cryptsetup: pid 1235 (root): cryptsetup reencrypt /dev/sda2\n\
             one: tmux: at's server at /tmp/tmux-1000/default has 1 session and 3 panes (tmux is \"block\")\n\
             one: inhibitor: crawl (archiving), pid 42 (at)\n\
             one: systemd job: start nixos-upgrade.service (running) for 5s or more\n\
             one: root filesystem: 98% used, and it's full at 97%\n\
             one: network: 12.50 MB/s is over the limit of 1.00 MB/s\n\
             one: load average: 12.50 is over the limit of 2\n\
             one: nixos-rebuild would change the system: /nix/store/aaa-nixos-system-one-26.05 → /nix/store/ccc-nixos-system-one-26.05\n\
             \n\
             three: failed to open a session: no route to host\n    second line\n\
             \n\
             four: couldn't evaluate the configuration: attribute 'boot' missing\n    at /etc/nixos/configuration.nix:3:5:\n"
        );
        assert_eq!(exit_status(&outcomes), 1);
        assert_eq!(exit_status(&outcomes[..2]), 2);
        assert_eq!(exit_status(&outcomes[1..2]), 0);
    }

    #[test]
    fn shows_checks_under_way() {
        let machine = |hostname: &str, check_rebuild: bool| Machine { hostname: hostname.into(), check_rebuild, ..test_machine() };
        let machines = [machine("one", true), machine("two", true), machine("three", false), machine("four", false)];
        let checks = [
            (&machines[0], Progress::Gathering),
            (&machines[1], Progress::Finishing(idle_facts(), vec![])),
            (&machines[2], Progress::Finishing(Facts { ram: None, ..idle_facts() }, vec![])),
            (&machines[3], Progress::Finishing(Facts { cpu: None, mem_total_bytes: None, ram: None, ..idle_facts() }, vec![])),
        ];
        assert_eq!(
            table(&checks, '⠙', false, &TimeZone::UTC),
            "MACHINE  OKAY  SCRUB  NIX  TMUX  OTHER  ROOT  SMART  LOAD  CPU  MODEL        RAM (GiB)       ECC  NET   REBUILD  REBOOT  KERNEL   BUILT        BOOTED\n\
             one      ⠙\n\
             two      yes                             45%  ok     0.50   16  9950X3D  64 - 1 - 0.4 - 1.2  yes  0.00  ⠙                6.18.54  09-25T14:35  09-30T08:27\n\
             three    yes                             45%  ok     0.50   16  9950X3D  ? = 61.4            yes  0.00                   6.18.54  09-25T14:35  09-30T08:27\n\
             four     yes                             45%  ok     0.50    ?  ?        ?                   yes  0.00                   6.18.54  09-25T14:35  09-30T08:27\n"
        );
    }

    #[test]
    fn counts_tmux_by_policy() {
        let cell = |machine: &Machine, facts: &Facts| {
            let cell = tmux_cell(machine, facts);
            (cell.spans[0].0, cell.spans[0].1.clone())
        };
        let mut facts = idle_facts();
        let block = test_machine();
        let resume = Machine { tmux: TmuxPolicy::Resume, resumable_commands: tmux::tests::patterns(&["rsync .*"]), ..test_machine() };
        assert_eq!(cell(&block, &facts), (Plain, "".into()));
        facts.tmux.push(tmux::tests::test_server());
        assert_eq!(cell(&block, &facts), (Red, "1".into()));
        // Two panes run something, and htop can't be resumed
        assert_eq!(cell(&resume, &facts), (Red, "2".into()));
        let lenient = Machine { resumable_commands: tmux::tests::patterns(&["rsync .*", "htop"]), ..resume.clone() };
        assert_eq!(cell(&lenient, &facts), (Green, "2".into()));
        facts.tmux[0].sessions.clear();
        assert_eq!(cell(&lenient, &facts), (Green, "0".into()));
        facts.tmux[0].error = Some("protocol version mismatch".into());
        assert_eq!(cell(&lenient, &facts), (Red, "?".into()));
        assert_eq!(cell(&block, &facts), (Red, "1".into()));
    }

    #[test]
    fn names_boot_trouble() {
        let mut facts = idle_facts();
        assert_eq!(other_reasons(&facts), Vec::<String>::new());
        facts.boot[0].missing_files.push("/boot/EFI/nixos/initrd.efi".into());
        assert_eq!(other_reasons(&facts), ["boot"]);
    }

    #[test]
    fn names_each_copy_program_once() {
        let mut facts = idle_facts();
        let copy = |pid, args: &str| Process { pid, ppid: 1, user: "root".into(), args: args.into() };
        let copies = vec![copy(1, "rsync -a /a /b"), copy(2, "cp -a /c /d"), copy(3, "/run/current-system/sw/bin/rsync -a /e /f")];
        facts.busy_processes.insert(Activity::Copy, copies);
        assert_eq!(other_reasons(&facts), ["cp", "rsync"]);
    }

    #[test]
    fn shows_smart_in_one_cell() {
        let cell = |facts: &Facts| {
            let cell = smart_cell(facts);
            (cell.spans[0].0, cell.spans[0].1.clone())
        };
        let disk = |path: &str, smart: Smart| DiskFacts { disk: Disk { path: path.into(), model: None, serial: None }, smart };
        let mut facts = idle_facts();
        assert_eq!(cell(&facts), (Green, "ok".into()));
        let disks = facts.disks.as_mut().unwrap();
        disks.push(disk("/dev/vda", Smart::Read { passed: None, warnings: BTreeMap::new(), incomplete: Some("no".into()) }));
        assert_eq!(cell(&facts), (Plain, "?".into()));
        let disks = facts.disks.as_mut().unwrap();
        disks[0].smart = Smart::Read { passed: Some(false), warnings: BTreeMap::new(), incomplete: None };
        disks.push(disk("/dev/sdb", Smart::Read { passed: Some(true), warnings: BTreeMap::from([("media_errors".into(), 1)]), incomplete: None }));
        disks.push(disk("/dev/sdc", Smart::NoAnswer { no_answer_within_secs: 10 }));
        assert_eq!(cell(&facts), (Red, "sda,sdb,sdc".into()));
        facts.disks = Some(vec![]);
        assert_eq!(cell(&facts), (Plain, "".into()));
        facts.disks = None;
        assert_eq!(cell(&facts), (Plain, "".into()));
    }

    #[test]
    fn shows_ecc_in_one_cell() {
        let cell = |edac: &Edac| {
            let cell = ecc_cell(Some(edac), None, false);
            (cell.spans[0].0, cell.spans[0].1.clone())
        };
        let mut edac = idle_facts().edac.unwrap();
        assert_eq!(cell(&edac), (Green, "yes".into()));
        edac.dimm_modes[1] = "Unknown".into();
        assert_eq!(cell(&edac), (Plain, "?".into()));
        edac.dimm_modes[0] = "None".into();
        assert_eq!(cell(&edac), (Yellow, "no".into()));
        edac.corrected_errors = 2;
        assert_eq!(cell(&edac), (Yellow, "2 CE".into()));
        edac.uncorrected_errors = 1;
        assert_eq!(cell(&edac), (Yellow, "1 UE,2 CE".into()));
        edac.corrected_errors = 0;
        assert_eq!(cell(&edac), (Yellow, "1 UE".into()));
        assert_eq!(cell(&Edac::default()), (Plain, "".into()));
        // A memory controller with no DIMM's mode, but with counts
        assert_eq!(cell(&Edac { corrected_errors: 1, ..Edac::default() }), (Yellow, "1 CE".into()));
        let unread = ecc_cell(None, None, false);
        assert_eq!((unread.spans[0].0, unread.spans[0].1.as_str()), (Plain, "?"));
    }

    #[test]
    fn shows_ecc_of_host() {
        let cell = |edac: Option<&Edac>| {
            let cell = ecc_cell(edac, Some(Ecc::Host), true);
            (cell.spans[0].0, cell.spans[0].1.clone())
        };
        assert_eq!(cell(Some(&Edac::default())), (Green, "host".into()));
        // Errors might have been counted.
        assert_eq!(cell(None), (Plain, "?".into()));
        // What the VM's own EDAC says about its DIMMs doesn't matter, but
        // the errors it counted do.
        let mut edac = Edac { dimm_modes: vec!["None".into()], ..Edac::default() };
        assert_eq!(cell(Some(&edac)), (Green, "host".into()));
        edac.corrected_errors = 1;
        assert_eq!(cell(Some(&edac)), (Yellow, "1 CE".into()));
    }

    #[test]
    fn shows_no_where_edac_doesnt_say() {
        let cell = |edac: &Edac| {
            let cell = ecc_cell(Some(edac), Some(Ecc::No), false);
            (cell.spans[0].0, cell.spans[0].1.clone())
        };
        assert_eq!(cell(&Edac::default()), (Yellow, "no".into()));
        assert_eq!(cell(&Edac { dimm_modes: vec!["Unknown".into()], ..Edac::default() }), (Yellow, "no".into()));
        // What EDAC does say wins, even of only some DIMMs.
        assert_eq!(cell(&idle_facts().edac.unwrap()), (Green, "yes".into()));
        assert_eq!(cell(&Edac { dimm_modes: vec!["SECDED".into(), "Unknown".into()], ..Edac::default() }), (Plain, "?".into()));
        assert_eq!(cell(&Edac { corrected_errors: 1, ..Edac::default() }), (Yellow, "1 CE".into()));
        let unread = ecc_cell(None, Some(Ecc::No), false);
        assert_eq!((unread.spans[0].0, unread.spans[0].1.as_str()), (Plain, "?"));
    }

    #[test]
    fn shows_host_only_on_a_vm() {
        let ecc = |setting: Option<Ecc>, virtualization: Option<&str>| {
            let machine = Machine { ecc: setting, ..test_machine() };
            let mut facts = idle_facts();
            facts.edac = Some(Edac::default());
            facts.virtualization = virtualization.map(String::from);
            let row = table_row(&machine, &Progress::Done(Ok((facts, vec![], None))), Plain.cell(""), '⠋', &TimeZone::UTC);
            let column = HEADER.iter().position(|&title| title == "ECC").unwrap();
            row[column].spans[0].1.clone()
        };
        assert_eq!(ecc(Some(Ecc::Host), Some("kvm")), "host");
        assert_eq!(ecc(Some(Ecc::Host), Some("none")), "");
        assert_eq!(ecc(Some(Ecc::Host), None), "");
        assert_eq!(ecc(None, Some("kvm")), "");
        assert_eq!(ecc(Some(Ecc::No), Some("kvm")), "no");
        assert_eq!(ecc(Some(Ecc::No), Some("none")), "no");
    }

    #[test]
    fn names_each_btrfs_operation_once() {
        let mut facts = idle_facts();
        facts.btrfs[0].exclusive_operation = "device replace".into();
        facts.btrfs[0].devices[0].missing = true;
        facts.btrfs.push(facts.btrfs[0].clone());
        assert_eq!(other_reasons(&facts), ["btrfs device replace", "btrfs device trouble"]);
    }

    #[test]
    fn json_reports() {
        let machine = test_machine();
        let json = |outcome: &Outcome| -> Value { serde_json::to_value(json_report(&machine, outcome)).unwrap() };
        let report = json(&blocked_outcome());
        let text = serde_json::to_string(&json_report(&machine, &idle_outcome(None))).unwrap();
        assert!(text.starts_with(r#"{"machine":"one","okay_to_reboot":true,"blockers":[],"needs_reboot":false,"reboot_reasons":[],"rebuild":null,"facts":{"boot_id":"#), "{text}");
        assert_eq!(report["okay_to_reboot"], false);
        assert_eq!(report["needs_reboot"], true);
        assert_eq!(report["reboot_reasons"], json!(["new kernel", "rebuilt systemd"]));
        assert_eq!(report["rebuild"], json!({"state": "stale", "toplevel": "/nix/store/ccc-nixos-system-one-26.05", "nix_path": "nixpkgs=/var/nixpkgs"}));
        assert_eq!(report["facts"]["systems"]["default_parts"]["kernel"], "/nix/store/bbb-linux-6.18.55");
        assert_eq!(report["blockers"][1], "btrfs on /: balance");
        assert_eq!(report["blockers"].as_array().unwrap().len(), 14);
        assert_eq!(report["facts"]["disks"][0]["smart"], json!({"passed": false, "warnings": {"Reallocated_Sector_Ct": 5}, "incomplete": null}));
        assert_eq!(report["facts"]["disks"][0]["serial"], "QM00001");
        assert_eq!(report["facts"]["lasting_jobs"][0]["type"], "start");
        assert_eq!(report["facts"]["root_used_percent"], 98);
        assert_eq!(report["facts"]["busy_processes"]["cryptsetup"][0]["pid"], 1235);
        assert_eq!(report["facts"]["btrfs"][0]["devices"][0]["missing"], true);
        assert_eq!(report["facts"]["inhibitors"][0]["who"], "crawl");
        assert_eq!(report["facts"]["tmux"][0]["pid"], 1234);
        assert_eq!(report["facts"]["tmux"][0]["sessions"][0]["windows"][0]["panes"][1]["running"], json!({"state": "typed", "command": "rsync -a /data/ /backup/"}));
        assert_eq!(report["facts"]["btrfs"][0]["mountpoint"], "/");
        assert_eq!(report["facts"]["btrfs"][0]["scrub"]["state"], "running");
        assert_eq!(report["facts"]["systems"]["default_kernel"], "6.18.55");
        assert_eq!(report["facts"]["systems"]["running_kernel_built_at"], Value::Null);
        assert_eq!(report["facts"]["booted_at"], "2026-09-30T08:27:56Z");
        assert_eq!(report["facts"]["cpu"], json!({"cores": 4, "model": "Intel(R) Core(TM) i5-6500 CPU @ 3.20GHz"}));
        assert_eq!(report["facts"]["mem_total_bytes"], 7_624_320u64 << 10);
        assert_eq!(report["facts"]["ram"], json!({"installed_bytes": 8u64 << 30, "gfx_bytes": 512 << 20, "firmware_bytes": 40_000 << 10, "kernel_bytes": 200_000 << 10}));
        assert_eq!(report["facts"]["edac"], json!({"dimm_modes": ["SECDED", "SECDED"], "corrected_errors": 3, "uncorrected_errors": 1}));
        assert_eq!(report["facts"]["virtualization"], "none");
        let report = json(&Err(anyhow!("no route to host")));
        assert_eq!(report, json!({"machine": "one", "okay_to_reboot": false, "error": "no route to host"}));
    }

    #[test]
    fn selects_machines() {
        let machines = [test_machine(), Machine { hostname: "two".into(), ..test_machine() }];
        let hostnames = |selected: Vec<&Machine>| selected.iter().map(|machine| machine.hostname.clone()).collect::<Vec<_>>();
        assert_eq!(hostnames(select(&machines, &[]).unwrap()), ["one", "two"]);
        assert_eq!(hostnames(select(&machines, &["two".into(), "one".into(), "two".into()]).unwrap()), ["two", "one"]);
        assert!(select(&machines, &["three".into()]).is_err());
        assert!(select(&[], &[]).is_err());
    }
}
