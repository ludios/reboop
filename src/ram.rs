//! Where a machine's installed RAM goes: what an integrated GPU, the
//! firmware and Linux each keep of it.  The rest of it is the usable RAM.

use crate::ssh::{QUICK, Session};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Serialize;

/// A machine's installed RAM, and what three things keep of it.  The rest
/// of it is the total usable RAM (/proc/meminfo's MemTotal).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Ram {
    /// The sizes of the memory modules, added up, as the firmware's DMI
    /// table gives them (on a VM, the RAM that the hypervisor says it gave).
    /// Every memory device in the table counts, so this is too much if one
    /// of them isn't RAM, like a persistent memory module.
    pub installed_bytes: u64,
    /// What the firmware set aside as the video memory of an integrated
    /// GPU, as far as the GPU's driver tells: the VRAM of an AMD GPU built
    /// into the CPU, as amdgpu sizes it, or the "Graphics Stolen Memory"
    /// that i915 claims in /proc/iomem for an Intel GPU.  0 if the machine
    /// doesn't have such a GPU, or if the driver doesn't tell, as when it
    /// isn't loaded, or when it's i915 with a GPU from Meteor Lake on, whose
    /// stolen memory it doesn't claim there: `firmware_bytes` then has the
    /// video memory.
    pub gfx_bytes: u64,
    /// What else of the installed RAM isn't "System RAM" in the firmware's
    /// memory map: e.g. what the firmware keeps for its own code and tables.
    pub firmware_bytes: u64,
    /// The "System RAM" in the firmware's memory map that MemTotal doesn't
    /// count: normally, mostly Linux's record of every page (64 bytes per
    /// 4 KiB page, which is 1.56% of the RAM) and its own code; on a VM,
    /// also what a memory balloon holds.
    pub kernel_bytes: u64,
}

/// Prints a line for each thing that [`parse`] reads: "range START END TYPE"
/// for each range of the firmware's memory map; "module BYTE..." with the
/// first bytes (in hex, 32 at most) of the DMI table's entry about each
/// memory module or empty slot (type 17); "amdgpu_vram BYTES ADDRESS
/// VENDOR..." for each GPU that amdgpu drives, with the GPU's PCI address
/// and the vendor of each PCI function in its slot; and "stolen START END"
/// for each range that /proc/iomem calls "Graphics Stolen Memory".
const READ: &str = r#"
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
        echo amdgpu_vram "$vram" "${device##*/}" $vendors
    fi
done
sed -n 's/^ *\([0-9a-f]*\)-\([0-9a-f]*\) : Graphics Stolen Memory$/stolen \1 \2/p' /proc/iomem
"#;

/// The size in bytes of a range of addresses, whose first and last address
/// are the next two of `words`, both in hex, with or without "0x" in front.
/// `None` if one of the two words is missing or isn't an address, if the
/// last address is below the first, or if the size doesn't fit in a u64.
fn range_bytes<'a>(words: &mut impl Iterator<Item = &'a str>) -> Option<u64> {
    let mut address = || {
        let word = words.next()?;
        u64::from_str_radix(word.strip_prefix("0x").unwrap_or(word), 16).ok()
    };
    let start = address()?;
    let end = address()?;
    end.checked_sub(start)?.checked_add(1)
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
        0xffff => bail!("the DMI table doesn't give the module's size"),
        // This value says that the size is in a later field, in MiB, as
        // the size of a module of 32 GiB or more is.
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
/// RAM of a machine whose MemTotal is `usable` bytes.  Fails if a line is
/// unexpected; if the DMI table doesn't list a memory module, or doesn't
/// give a module's size; if the firmware's memory map doesn't list any
/// "System RAM"; or if the sizes don't fit inside each other, as they may
/// not after RAM was added to a VM while it ran.
fn parse(output: &str, usable: u64) -> Result<Ram> {
    let mut installed = 0u64;
    // The "System RAM" in the firmware's memory map
    let mut handed = 0u64;
    let mut gfx = 0u64;
    for line in output.lines() {
        let context = || format!("unexpected line {line:?}");
        let add = |total: u64, bytes: u64| total.checked_add(bytes).with_context(context);
        let (kind, rest) = line.split_once(' ').ok_or_else(|| anyhow!(context()))?;
        let mut words = rest.split(' ');
        match kind {
            "range" => {
                let size = range_bytes(&mut words).with_context(context)?;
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
                let address = words.next().with_context(context)?;
                // The VRAM of a GPU built into the CPU is a part of the RAM.
                // Such a GPU shares its slot with the CPU's other devices
                // or, in a CPU from before Zen, is the device 01.0 of bus 00,
                // which has only bridges and built-in devices.  A graphics
                // card has VRAM of its own; it's behind a bridge, with only
                // its own functions in its slot.
                if address.ends_with(":00:01.0") || words.any(|vendor| vendor == AMD_CPU_VENDOR) {
                    gfx = add(gfx, vram)?;
                }
            }
            "stolen" => gfx = add(gfx, range_bytes(&mut words).with_context(context)?)?,
            _ => bail!(context()),
        }
    }
    ensure!(installed > 0, "/sys/firmware/dmi/entries, where the dmi-sysfs module shows the DMI table, doesn't list a memory module");
    ensure!(handed > 0, "/sys/firmware/memmap, the firmware's memory map, doesn't list any System RAM");
    let kept = installed.checked_sub(handed).with_context(|| format!("the firmware's memory map lists {handed} bytes of System RAM, more than the {installed} bytes installed"))?;
    let firmware = kept.checked_sub(gfx).with_context(|| format!("the video memory is {gfx} bytes, more than the {kept} bytes of the installed RAM that aren't System RAM in the firmware's memory map"))?;
    let kernel = handed.checked_sub(usable).with_context(|| format!("MemTotal is {usable} bytes, more than the {handed} bytes of System RAM in the firmware's memory map"))?;
    Ok(Ram { installed_bytes: installed, gfx_bytes: gfx, firmware_bytes: firmware, kernel_bytes: kernel })
}

/// Where the installed RAM of the machine at the other end of `session`
/// goes, given its MemTotal in bytes (`usable_bytes`).  Fails if something
/// can't be read; if the DMI table or the firmware's memory map isn't
/// there, or doesn't list any RAM; or if the sizes don't fit inside each
/// other.
pub fn read(session: &mut Session, usable_bytes: u64) -> Result<Ram> {
    parse(&session.run_ok(READ, QUICK)?, usable_bytes)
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
    fn sizes_ranges() {
        let size = |words: &str| range_bytes(&mut words.split(' '));
        assert_eq!(size("0x0 0x9ffff"), Some(0xa0000));
        assert_eq!(size("9a000000 9bffffff"), Some(32 << 20));
        assert_eq!(size("0x0 0xffffffffffffffff"), None);
        assert_eq!(size("0x2 0x1"), None);
        assert_eq!(size("0x 0x1"), None);
        assert_eq!(size("0x1"), None);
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
            "range 0x0 0x9ffff System RAM\n\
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

    /// The MemTotal, in bytes, of the machine that [`output`] is from.
    const USABLE: u64 = 64_404_640 << 10;

    #[test]
    fn splits_the_installed_ram() {
        let handed = 0xa0000 + 0x9ff0_0000 + 0xf_1dd8_0000u64;
        let ram = parse(&output("amdgpu_vram 1073741824 0000:06:00.0 0x1002 0x1002 0x1022 0x1022\n"), USABLE).unwrap();
        assert_eq!(ram, Ram { installed_bytes: 64 << 30, gfx_bytes: 1 << 30, firmware_bytes: (64 << 30) - handed - (1 << 30), kernel_bytes: handed - USABLE });
        // A graphics card's VRAM isn't a part of the RAM.
        assert_eq!(parse(&output("amdgpu_vram 17163091968 0000:03:00.0 0x1002 0x1002\n"), USABLE).unwrap().gfx_bytes, 0);
        // A GPU built into a CPU from before Zen
        assert_eq!(parse(&output("amdgpu_vram 536870912 0000:00:01.0 0x1002 0x1002\n"), USABLE).unwrap().gfx_bytes, 512 << 20);
        // Between the System RAM below 4 GiB and the next range
        let stolen = parse(&output("stolen a0200000 a21fffff\n"), USABLE).unwrap();
        assert_eq!(stolen, Ram { gfx_bytes: 32 << 20, firmware_bytes: ram.firmware_bytes + (1 << 30) - (32 << 20), ..ram });
        assert_eq!(parse(&output(""), USABLE).unwrap().gfx_bytes, 0);
    }

    #[test]
    fn rejects_what_doesnt_fit() {
        let error = |output: &str, usable: u64| format!("{:#}", parse(output, usable).unwrap_err());
        assert!(error(&output("amdgpu_vram 2147483648 0000:06:00.0 0x1002 0x1022\n"), USABLE).starts_with("the video memory is 2147483648 bytes, more than"));
        assert!(error(&output("range 0x2000000000 0x2fffffffff System RAM\n"), USABLE).starts_with("the firmware's memory map lists"));
        assert!(error(&output(""), 64 << 30).starts_with("MemTotal is"));
        assert!(error(&output("").replace("module", "nodule"), USABLE).starts_with("unexpected line \"nodule"));
        assert!(error("range 0x0 0xfff System RAM\n", 1024).starts_with("/sys/firmware/dmi/entries,"));
        assert!(error(&output("").replace("System RAM", "Reserved"), USABLE).starts_with("/sys/firmware/memmap,"));
        assert!(error(&output("MemTotal: 1 kB\n"), USABLE).starts_with("unexpected line"));
        assert!(error(&output("amdgpu_vram\n"), USABLE).starts_with("unexpected line"));
        assert!(error(&output("amdgpu_vram 1073741824\n"), USABLE).starts_with("unexpected line"));
        assert!(error(&output("stolen 9a000000\n"), USABLE).starts_with("unexpected line"));
        assert!(error(&output("range 0x0 0xfff\n"), USABLE).starts_with("unexpected line"));
        assert!(error(&output("module 11 zz\n"), USABLE).starts_with("unexpected line"));
    }
}
