//! A machine's CPU: how many cores it has, and its model.

use crate::ssh::{QUICK, Session};
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::collections::BTreeSet;

/// A machine's CPU, or its CPUs if it has more than one socket.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Cpu {
    /// How many cores are online, in all the sockets, not counting a core's
    /// extra threads (SMT, or Hyper-Threading).
    pub cores: usize,
    /// The model, as the first "model name" line of /proc/cpuinfo gives it,
    /// e.g. "AMD Ryzen 9 9950X3D 16-Core Processor".  In a VM, it's the
    /// model that the hypervisor shows, which may be the host's, with the
    /// host's number of cores in it.
    pub model: String,
}

/// The brands that [`Cpu::short_model`] leaves out.
const BRANDS: [&str; 2] = ["AMD", "Intel"];

/// The trademark signs that [`Cpu::short_model`] leaves out.
const TRADEMARKS: [&str; 6] = ["(R)", "(r)", "(TM)", "(tm)", "®", "™"];

/// The words that tell apart CPUs with the same model number, like the "HX
/// PRO" of "AMD Ryzen AI 9 HX PRO 370", which [`Cpu::short_model`] keeps
/// (in any case) where they come right before the model number.
const SKU_WORDS: [&str; 4] = ["HX", "MAX", "MAX+", "PRO"];

/// Whether `word`, from a CPU's model, looks like its model number, like
/// "9950X3D", "i7-8700K" or "N100": it has a digit and 3 characters or
/// more, but it isn't an ordinal (like the "13th" of "13th Gen"), doesn't
/// have a "." (like a clock speed or a version, "3.70GHz" or "2.5+"), and
/// isn't one of qemu's words for its generic models: a version suffix (the
/// "-v4" of "EPYC-Rome-v4"), a placeholder (the "xx" of "E312xx"), or a
/// word size ("32-bit").
fn is_model_number(word: &str) -> bool {
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let ordinal = ["st", "nd", "rd", "th"].iter().any(|suffix| word.strip_suffix(suffix).is_some_and(digits));
    let qemu = word.contains("xx") || word.ends_with("-bit");
    let unversioned = word.rsplit_once("-v").filter(|(_, version)| digits(version)).map_or(word, |(name, _)| name);
    word.chars().count() >= 3 && unversioned.bytes().any(|byte| byte.is_ascii_digit()) && !word.contains('.') && !ordinal && !qemu
}

/// Whether `word`, from a CPU's model, is a version, like the "v4" of a Xeon
/// "E5-2680 v4", or the "V2" of a Xeon "E3-1230 V2".
fn is_version(word: &str) -> bool {
    word.strip_prefix(['v', 'V']).is_some_and(|number| !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()))
}

/// What [`Cpu::short_model`] shows for `model` (without trademark signs)
/// if it doesn't have a model number, as where a VM's hypervisor shows a
/// generic model: "?" and the words of `model` without the brand or
/// "Processor", and with only the first item of what's in its parentheses,
/// e.g. "? EPYC-Rome" for "AMD EPYC-Rome Processor", or "? Xeon Skylake"
/// for "Intel Xeon Processor (Skylake, IBRS)"; or "?" and `model` if that
/// leaves no words.
fn generic_model(model: &str) -> String {
    let (before, rest) = model.split_once('(').unwrap_or((model, ""));
    let (inside, after) = rest.split_once(')').unwrap_or((rest, ""));
    let first = inside.split_once(',').map_or(inside, |(first, _)| first);
    let shown = |word: &&str| !BRANDS.contains(word) && !word.eq_ignore_ascii_case("Processor");
    let words: Vec<&str> = [before, first, after].iter().flat_map(|text| text.split_whitespace()).filter(shown).collect();
    if words.is_empty() {
        return format!("? {}", model.trim());
    }
    format!("? {}", words.join(" "))
}

impl Cpu {
    /// The model number (see [`is_model_number`]) in the model, with the
    /// [`SKU_WORDS`] right before it, and its version if the next word is
    /// one, without trademark signs: e.g. "9950X3D" for "AMD Ryzen 9 9950X3D
    /// 16-Core Processor", "HX PRO 370" for "AMD Ryzen AI 9 HX PRO 370 w/
    /// Radeon 890M", "i7-8700K" for "Intel(R) Core(TM) i7-8700K CPU @
    /// 3.70GHz", or "E5-2680 v4" for "Intel(R) Xeon(R) CPU E5-2680 v4 @
    /// 2.40GHz".  Where the model doesn't have a word like a model number,
    /// see [`generic_model`].
    pub fn short_model(&self) -> String {
        let mut model = self.model.clone();
        // A space in place of a sign, as in "Core(TM)2 Duo", except before a
        // "-", as in "FX(tm)-8350"
        for sign in TRADEMARKS {
            model = model.replace(&format!("{sign}-"), "-").replace(sign, " ");
        }
        // The model number of a Westmere-EX Xeon, like "E7- 4870", in one word
        model = model.replace("- ", "-");
        let words: Vec<&str> = model.split_whitespace().filter(|word| !BRANDS.contains(word)).collect();
        let Some(number) = words.iter().position(|word| is_model_number(word)) else { return generic_model(&model) };
        let mut start = number;
        while start > 0 && SKU_WORDS.iter().any(|sku| sku.eq_ignore_ascii_case(words[start - 1])) {
            start -= 1;
        }
        let end = if words.get(number + 1).is_some_and(|word| is_version(word)) { number + 2 } else { number + 1 };
        words[start..end].join(" ")
    }
}

/// Parses `line`, /proc/cpuinfo's first "model name\t: MODEL" line (empty
/// if it doesn't have one), returning MODEL.
fn parse_model(line: &str) -> Result<String> {
    ensure!(!line.is_empty(), "/proc/cpuinfo doesn't name the model");
    let model = line.split_once(':').filter(|(key, _)| key.trim_end() == "model name").map(|(_, model)| model.trim());
    let model = model.filter(|model| !model.is_empty()).with_context(|| format!("unexpected model name line {line:?}"))?;
    Ok(model.to_string())
}

/// Prints the core_cpus_list of each online CPU: the CPUs that share its
/// core, which is the same list for each CPU of that core.  (An offline CPU
/// doesn't have a topology directory.)
const READ_CORES: &str = "cat /sys/devices/system/cpu/cpu[0-9]*/topology/core_cpus_list";

/// Counts the cores in `output`, which is what [`READ_CORES`] prints: the
/// different lists in it.
fn count_cores(output: &str) -> Result<usize> {
    let mut cores = BTreeSet::new();
    for list in output.lines() {
        let valid = !list.is_empty() && list.bytes().all(|byte| byte.is_ascii_digit() || byte == b',' || byte == b'-');
        ensure!(valid, "unexpected core_cpus_list {list:?}");
        cores.insert(list);
    }
    ensure!(!cores.is_empty(), "the core_cpus_list files didn't list any CPU");
    Ok(cores.len())
}

/// The CPU of the machine at the other end of `session`.  Fails if
/// /proc/cpuinfo doesn't name the model (as on 64-bit ARM), or if a CPU's topology
/// can't be read.
pub fn read(session: &mut Session) -> Result<Cpu> {
    let model = parse_model(&session.run_ok("sed -n '/^model name/{p;q}' /proc/cpuinfo", QUICK)?)?;
    let cores = count_cores(&session.run_ok(READ_CORES, QUICK)?)?;
    Ok(Cpu { cores, model })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_model() {
        assert_eq!(parse_model("model name\t: AMD Ryzen 9 9950X3D 16-Core Processor\n").unwrap(), "AMD Ryzen 9 9950X3D 16-Core Processor");
        for line in ["model name\t: \n", "model\t\t: 68\n", "AMD Ryzen 9 9950X3D\n"] {
            assert!(parse_model(line).unwrap_err().to_string().starts_with("unexpected"), "{line:?}");
        }
        assert_eq!(parse_model("").unwrap_err().to_string(), "/proc/cpuinfo doesn't name the model");
    }

    #[test]
    fn counts_cores() {
        // 2 cores with 2 threads each, and 2 cores with 1 thread each, like
        // an Intel CPU with performance and efficient cores
        assert_eq!(count_cores("0-1\n0-1\n2,4\n3\n2,4\n5\n").unwrap(), 4);
        for output in ["", "\n", "0-1\nCPU 2\n"] {
            assert!(count_cores(output).is_err(), "{output:?}");
        }
    }

    #[test]
    fn shortens_models() {
        let short = |model: &str| Cpu { cores: 1, model: model.into() }.short_model();
        assert_eq!(short("AMD Ryzen 9 9950X3D 16-Core Processor"), "9950X3D");
        assert_eq!(short("AMD Ryzen AI 9 HX PRO 370 w/ Radeon 890M"), "HX PRO 370");
        assert_eq!(short("AMD Ryzen AI 9 HX 370 w/ Radeon 890M"), "HX 370");
        assert_eq!(short("AMD RYZEN AI MAX+ PRO 395 w/ Radeon 8060S"), "MAX+ PRO 395");
        assert_eq!(short("AMD Ryzen 7 PRO 4750U with Radeon Graphics"), "PRO 4750U");
        assert_eq!(short("AMD EPYC 7763 64-Core Processor"), "7763");
        assert_eq!(short("Intel(R) Xeon(R) CPU Max 9480"), "Max 9480");
        assert_eq!(short("AMD FX(tm)-8350 Eight-Core Processor"), "FX-8350");
        assert_eq!(short("AMD Athlon(tm) II X2 250 Processor"), "250");
        assert_eq!(short("Intel(R) Core(TM) i7-8700K CPU @ 3.70GHz"), "i7-8700K");
        assert_eq!(short("13th Gen Intel(R) Core(TM) i9-13900K"), "i9-13900K");
        assert_eq!(short("Intel(R) N100"), "N100");
        assert_eq!(short("Intel(R) Xeon(R) CPU E5-2680 v4 @ 2.40GHz"), "E5-2680 v4");
        assert_eq!(short("Intel(R) Xeon(R) CPU           X5650  @ 2.67GHz"), "X5650");
        assert_eq!(short("Intel(R) Xeon(R) CPU E3-1230 V2 @ 3.30GHz"), "E3-1230 V2");
        assert_eq!(short("Intel(R) Xeon(R) CPU E7- 4870  @ 2.40GHz"), "E7-4870");
        assert_eq!(short("Intel(R) Core(TM)2 Duo CPU     E8400  @ 3.00GHz"), "E8400");
        assert_eq!(short("Intel(R) Xeon(R) CPU @ 2.20GHz"), "? Xeon CPU @ 2.20GHz");
        // Some of qemu's generic models
        assert_eq!(short("AMD EPYC-Rome Processor"), "? EPYC-Rome");
        assert_eq!(short("AMD EPYC-Milan Processor"), "? EPYC-Milan");
        assert_eq!(short("AMD EPYC-Milan-v2 Processor"), "? EPYC-Milan-v2");
        assert_eq!(short("Intel Xeon E312xx (Sandy Bridge)"), "? Xeon E312xx Sandy Bridge");
        assert_eq!(short("Common 32-bit KVM processor"), "? Common 32-bit KVM");
        assert_eq!(short("AMD EPYC-Rome-v4 Processor (no XSAVES)"), "? EPYC-Rome-v4 no XSAVES");
        assert_eq!(short("Intel Processor"), "? Intel Processor");
        // A model number after parentheses (a made-up model)
        assert_eq!(short("VIA Nano processor (1.6GHz Capable) U2250"), "U2250");
        assert_eq!(short("Intel Xeon Processor (Skylake, IBRS)"), "? Xeon Skylake");
        assert_eq!(short("Intel Core Processor (Haswell, no TSX, IBRS)"), "? Core Haswell");
        assert_eq!(short("Common KVM processor"), "? Common KVM");
        assert_eq!(short("QEMU Virtual CPU version 2.5+"), "? QEMU Virtual CPU version 2.5+");
    }
}
