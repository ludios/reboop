//! Where a machine's installed RAM goes: what an integrated GPU, the
//! firmware and Linux each keep of it, and what is left to use.

use crate::ssh::{QUICK, Session};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Serialize;

/// A machine's installed RAM and its four parts, which add up to it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Ram {
    /// The sizes of the memory modules, added up, as the firmware's DMI
    /// table gives them (on a VM, the RAM that the hypervisor says it gave).
    pub installed_bytes: u64,
    /// What the firmware set aside as the video memory of a GPU that has
    /// none of its own: an AMD one built into the CPU (as amdgpu sizes its
    /// VRAM), or an Intel one (the "Graphics Stolen Memory" in /proc/iomem).
    /// 0 if the machine has no such GPU, or if it has an AMD one that
    /// amdgpu isn't driving.
    pub gfx_bytes: u64,
    /// What else of the installed RAM the firmware didn't hand to Linux as
    /// RAM: e.g. what it keeps for its own code and tables.
    pub firmware_bytes: u64,
    /// What Linux was handed as RAM but doesn't count in MemTotal: mostly
    /// its record of every page (1.56% of the RAM), and its own code.
    pub kernel_bytes: u64,
    /// The total usable RAM: /proc/meminfo's MemTotal.
    pub usable_bytes: u64,
}

/// Prints a line for each thing that [`parse`] reads: MemTotal's own line;
/// "range START END TYPE" for each range of the memory map that the firmware
/// gave Linux; "module BYTE..." with the first 32 bytes (in hex) of the DMI
/// table's entry about each memory module or empty slot (type 17);
/// "amdgpu_vram BYTES VENDOR..." for each GPU that amdgpu drives, with the
/// vendor of each PCI function in the GPU's slot; and "stolen START END" for
/// an Intel GPU's stolen memory.
const READ: &str = r#"
grep '^MemTotal:' /proc/meminfo || exit 1
for dir in /sys/firmware/memmap/*; do
    # A pattern that matches nothing stays as it is.
    if [ -e "$dir/type" ]; then
        start=$(cat "$dir/start") && end=$(cat "$dir/end") && type=$(cat "$dir/type") || exit 1
        echo "range $start $end $type"
    fi
done
for file in /sys/firmware/dmi/entries/17-*/raw; do
    if [ -e "$file" ]; then
        bytes=$(od -An -v -tx1 -N32 "$file") || exit 1
        # Unquoted, to put od's lines on one line
        echo module $bytes
    fi
done
for file in /sys/bus/pci/devices/*/mem_info_vram_total; do
    if [ -e "$file" ]; then
        device=${file%/*}
        vram=$(cat "$file") && vendors=$(cat "${device%.*}".*/vendor) || exit 1
        echo amdgpu_vram "$vram" $vendors
    fi
done
sed -n 's/^ *\([0-9a-f]*\)-\([0-9a-f]*\) : Graphics Stolen Memory$/stolen \1 \2/p' /proc/iomem
"#;

/// Parses /proc/meminfo's "MemTotal: KIBIBYTES kB" line, returning bytes.
fn parse_mem_total(line: &str) -> Result<u64> {
    let context = || format!("unexpected MemTotal line {line:?}");
    let rest = line.strip_prefix("MemTotal:").with_context(context)?;
    let kibibytes: u64 = rest.trim().strip_suffix(" kB").with_context(context)?.parse().with_context(context)?;
    kibibytes.checked_mul(1024).with_context(context)
}

/// The size in bytes of the range of addresses from `start` to `end`, the
/// last address in it, both in hex, with or without "0x" in front.
fn range_bytes(start: &str, end: &str) -> Option<u64> {
    let address = |text: &str| u64::from_str_radix(text.strip_prefix("0x").unwrap_or(text), 16).ok();
    address(end)?.checked_sub(address(start)?)?.checked_add(1)
}

/// The size in bytes of the memory module that `entry` is about; 0 if it's
/// about an empty slot.  `entry` is the start of an SMBIOS Memory Device
/// (type 17) structure: its first 32 bytes, or all of it if it's shorter.
fn module_bytes(entry: &[u8]) -> Result<u64> {
    ensure!(entry.len() >= 2 && entry[0] == 17, "not about a memory module");
    // The fields end where the structure's length (its second byte) says;
    // its strings come after them.
    let fields = &entry[..entry.len().min(usize::from(entry[1]))];
    ensure!(fields.len() >= 0x0e, "too short to have a size");
    let size = u16::from_le_bytes([fields[0x0c], fields[0x0d]]);
    let bytes = match size {
        0xffff => bail!("the firmware doesn't know the module's size"),
        // A module of 32 GiB or more has its size in MiB in a later field.
        0x7fff => {
            let extended: [u8; 4] = fields.get(0x1c..0x20).context("too short to have an extended size")?.try_into().expect("four bytes");
            u64::from(u32::from_le_bytes(extended) & 0x7fff_ffff) << 20
        }
        // The top bit says that the rest is in KiB, not MiB.
        _ if size & 0x8000 != 0 => u64::from(size & 0x7fff) << 10,
        _ => u64::from(size) << 20,
    };
    Ok(bytes)
}

/// The PCI vendor ID of AMD's CPUs, and of the devices built into them
/// other than the GPU and its audio function (which have ATI's ID).
const AMD_CPU_VENDOR: &str = "0x1022";

/// Parses `output`, which is what [`READ`] prints, and splits the installed
/// RAM into its parts.  Fails if a line is unexpected, if the DMI table
/// doesn't give the size of a memory module, or if the sizes don't fit
/// inside each other, as when RAM was added to a VM while it ran.
fn parse(output: &str) -> Result<Ram> {
    let mut usable = None;
    let mut installed = 0u64;
    // What the firmware handed to Linux as RAM
    let mut handed = 0u64;
    let mut gfx = 0u64;
    for line in output.lines() {
        let context = || format!("unexpected line {line:?}");
        let add = |total: u64, bytes: u64| total.checked_add(bytes).with_context(context);
        let (kind, rest) = line.split_once(' ').ok_or_else(|| anyhow!(context()))?;
        let mut words = rest.split(' ');
        match kind {
            "MemTotal:" => {
                ensure!(usable.is_none(), context());
                usable = Some(parse_mem_total(line)?);
            }
            "range" => {
                let size = words.next().zip(words.next()).and_then(|(start, end)| range_bytes(start, end)).with_context(context)?;
                // The rest of the line is the type, which can have spaces.
                if rest.splitn(3, ' ').nth(2).with_context(context)? == "System RAM" {
                    handed = add(handed, size)?;
                }
            }
            "module" => {
                let entry: Vec<u8> = words.map(|byte| u8::from_str_radix(byte, 16)).collect::<Result<_, _>>().with_context(context)?;
                installed = add(installed, module_bytes(&entry).with_context(context)?)?;
            }
            "amdgpu_vram" => {
                let vram: u64 = words.next().with_context(context)?.parse().with_context(context)?;
                // A GPU built into the CPU shares its slot with the CPU's
                // other devices, and its VRAM is a part of the RAM; a
                // graphics card has only its own functions in its slot, and
                // VRAM of its own.
                if words.any(|vendor| vendor == AMD_CPU_VENDOR) {
                    gfx = add(gfx, vram)?;
                }
            }
            "stolen" => {
                let size = words.next().zip(words.next()).and_then(|(start, end)| range_bytes(start, end)).with_context(context)?;
                gfx = add(gfx, size)?;
            }
            _ => bail!(context()),
        }
    }
    let usable = usable.context("/proc/meminfo has no MemTotal")?;
    ensure!(installed > 0, "the DMI table (/sys/firmware/dmi/entries) doesn't list a memory module");
    ensure!(handed > 0, "the firmware's memory map (/sys/firmware/memmap) doesn't list any RAM");
    let kept = installed.checked_sub(handed).with_context(|| format!("the firmware's memory map lists {handed} bytes of RAM, more than the {installed} bytes installed"))?;
    let firmware = kept.checked_sub(gfx).with_context(|| format!("the GPU has {gfx} bytes, more than the {kept} bytes of installed RAM that the firmware kept from Linux"))?;
    let kernel = handed.checked_sub(usable).with_context(|| format!("MemTotal is {usable} bytes, more than the {handed} bytes of RAM in the firmware's memory map"))?;
    Ok(Ram { installed_bytes: installed, gfx_bytes: gfx, firmware_bytes: firmware, kernel_bytes: kernel, usable_bytes: usable })
}

/// Where the installed RAM of the machine at the other end of `session`
/// goes.  Fails where [`parse`] does, or if something can't be read.
pub fn read(session: &mut Session) -> Result<Ram> {
    parse(&session.run_ok(READ, QUICK)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The start of a DMI entry about a memory module whose 16-bit size
    /// field is `size`, and whose extended size field is `extended`.
    fn entry(size: u16, extended: u32) -> Vec<u8> {
        let mut entry = vec![0; 32];
        entry[0] = 17;
        entry[1] = 0x54;
        entry[0x0c..0x0e].copy_from_slice(&size.to_le_bytes());
        entry[0x1c..0x20].copy_from_slice(&extended.to_le_bytes());
        entry
    }

    #[test]
    fn parses_mem_total() {
        assert_eq!(parse_mem_total("MemTotal:       64404612 kB").unwrap(), 64404612 * 1024);
        assert_eq!(parse_mem_total("MemTotal: 1 kB").unwrap(), 1024);
        assert!(parse_mem_total("MemTotal:       64404612").is_err());
        assert!(parse_mem_total("MemFree:        64404612 kB").is_err());
        assert!(parse_mem_total("MemTotal:       -1 kB").is_err());
        assert!(parse_mem_total(&format!("MemTotal: {} kB", u64::MAX)).is_err());
    }

    #[test]
    fn sizes_ranges() {
        assert_eq!(range_bytes("0x0", "0x9ffff"), Some(0xa0000));
        assert_eq!(range_bytes("9a000000", "9bffffff"), Some(32 << 20));
        assert_eq!(range_bytes("0x0", "0xffffffffffffffff"), None);
        assert_eq!(range_bytes("0x2", "0x1"), None);
        assert_eq!(range_bytes("0x", "0x1"), None);
    }

    #[test]
    fn sizes_memory_modules() {
        assert_eq!(module_bytes(&entry(0, 0)).unwrap(), 0);
        assert_eq!(module_bytes(&entry(16384, 0)).unwrap(), 16 << 30);
        assert_eq!(module_bytes(&entry(0x8000 | 512, 0)).unwrap(), 512 << 10);
        // The top bit of the extended size is reserved.
        assert_eq!(module_bytes(&entry(0x7fff, 0x8000_0000 | 65536)).unwrap(), 64 << 30);
        assert!(module_bytes(&entry(0xffff, 0)).is_err());
        // An entry from before SMBIOS 2.7, which ends before the extended
        // size: the bytes after its end are its strings.
        let mut old = entry(2048, 0x4d4d_4944);
        old[1] = 0x1b;
        assert_eq!(module_bytes(&old).unwrap(), 2048 << 20);
        old[0x0c..0x0e].copy_from_slice(&0x7fffu16.to_le_bytes());
        assert!(module_bytes(&old).is_err());
        assert!(module_bytes(&entry(2048, 0)[..0x0d]).is_err());
        let mut other_type = entry(2048, 0);
        other_type[0] = 16;
        assert!(module_bytes(&other_type).is_err());
        assert!(module_bytes(&[]).is_err());
    }

    /// What [`READ`] prints on a machine with two 32 GiB modules, an empty
    /// slot, and these `gpu_lines`.
    fn output(gpu_lines: &str) -> String {
        let module = |entry: Vec<u8>| entry.iter().map(|byte| format!(" {byte:02x}")).collect::<String>();
        format!(
            "MemTotal:       64404640 kB\n\
             range 0x0 0x9ffff System RAM\n\
             range 0xa0000 0xfffff Reserved\n\
             range 0x100000 0x9fffffff System RAM\n\
             range 0xa0000000 0xa01fffff ACPI Non-volatile Storage\n\
             range 0x100000000 0x101dd7ffff System RAM\n\
             range 0xfd00000000 0xffffffffff Reserved\n\
             module{}\nmodule{}\nmodule{}\n{gpu_lines}",
            module(entry(0x7fff, 32768)),
            module(entry(0, 0)),
            module(entry(0x7fff, 32768)),
        )
    }

    #[test]
    fn splits_the_installed_ram() {
        let handed = 0xa0000 + 0x9ff0_0000 + 0xf_1dd8_0000u64;
        let usable = 64404640 * 1024;
        let ram = parse(&output("amdgpu_vram 1073741824 0x1002 0x1002 0x1022 0x1022\n")).unwrap();
        assert_eq!(
            ram,
            Ram { installed_bytes: 64 << 30, gfx_bytes: 1 << 30, firmware_bytes: (64 << 30) - handed - (1 << 30), kernel_bytes: handed - usable, usable_bytes: usable }
        );
        assert_eq!(ram.gfx_bytes + ram.firmware_bytes + ram.kernel_bytes + ram.usable_bytes, ram.installed_bytes);
        // A graphics card's VRAM isn't a part of the RAM.
        assert_eq!(parse(&output("amdgpu_vram 17163091968 0x1002 0x1002\n")).unwrap().gfx_bytes, 0);
        assert_eq!(parse(&output("stolen 9a000000 9bffffff\n")).unwrap().gfx_bytes, 32 << 20);
        assert_eq!(parse(&output("")).unwrap().gfx_bytes, 0);
    }

    #[test]
    fn rejects_what_doesnt_fit() {
        let error = |output: &str| format!("{:#}", parse(output).unwrap_err());
        assert!(error(&output("amdgpu_vram 2147483648 0x1002 0x1022\n")).starts_with("the GPU has 2147483648 bytes, more than"));
        assert!(error(&output("range 0x2000000000 0x2fffffffff System RAM\n")).starts_with("the firmware's memory map lists"));
        assert!(error(&output("").replace("64404640", "66100000")).starts_with("MemTotal is"));
        assert!(error(&output("").replace("module", "nodule")).starts_with("unexpected line \"nodule"));
        assert!(error("MemTotal: 1 kB\nrange 0x0 0xfff System RAM\n").starts_with("the DMI table"));
        assert!(error(&output("").replace("System RAM", "Reserved")).starts_with("the firmware's memory map (/sys/firmware/memmap) doesn't list any RAM"));
        assert!(error(&output("").replacen("MemTotal:", "MemFree:", 1)).starts_with("unexpected line"));
        assert!(error(&output("MemTotal: 1 kB\n")).starts_with("unexpected line"));
        assert!(error(&output("amdgpu_vram\n")).starts_with("unexpected line"));
        assert!(error(&output("stolen 9a000000\n")).starts_with("unexpected line"));
        assert!(error(&output("range 0x0 0xfff\n")).starts_with("unexpected line"));
        assert!(error(&output("module 11 zz\n")).starts_with("unexpected line"));
    }
}
