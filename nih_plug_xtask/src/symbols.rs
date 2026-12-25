use anyhow::{bail, Context, Result};
use std::fs;
use std::path::Path;

/// Check whether a binary exports the specified symbol. Used to detect the plugin formats supported
/// by a plugin library. Returns an error if the binary cuuld not be read. This function will also
/// parse non-native binaries.
pub fn exported<P: AsRef<Path>>(binary: P, symbol: &str) -> Result<bool> {
    // Parsing the raw binary instead of relying on nm-like tools makes cross compiling a bit easier
    let bytes = fs::read(&binary)
        .with_context(|| format!("Could not read '{}'", binary.as_ref().display()))?;
    match goblin::Object::parse(&bytes)? {
        goblin::Object::Elf(obj) => Ok(obj
            .dynsyms
            .iter()
            // We don't filter by functions here since we need to export a constant for CLAP
            .any(|sym| !sym.is_import() && obj.dynstrtab.get_at(sym.st_name) == Some(symbol))),
        goblin::Object::Mach(obj) => {
            let obj = match obj {
                goblin::mach::Mach::Fat(arches) => match arches
                    .get(0)
                    .context("Fat Mach-O binary without any binaries")?
                {
                    goblin::mach::SingleArch::MachO(obj) => obj,
                    // THis shouldn't be hit
                    goblin::mach::SingleArch::Archive(_) => {
                        anyhow::bail!(
                            "'{}' contained an unexpected Mach-O archive",
                            binary.as_ref().display()
                        )
                    }
                },
                goblin::mach::Mach::Binary(obj) => obj,
            };

            // XXX: Why are all exported symbols on macOS prefixed with an underscore?
            let symbol = format!("_{symbol}");

            Ok(obj.exports()?.into_iter().any(|sym| sym.name == symbol))
        }
        goblin::Object::PE(obj) => Ok(obj.exports.iter().any(|sym| sym.name == Some(symbol))),
        obj => bail!("Unsupported object type: {:?}", obj),
    }
}

/// Read the registration record from a thin slice before combining universal builds.
pub fn au_metadata(binary: &Path) -> Result<Vec<u8>> {
    let bytes = fs::read(binary)?;
    if let goblin::Object::Mach(goblin::mach::Mach::Binary(obj)) = goblin::Object::parse(&bytes)? {
        for section in obj.segments.sections().flatten() {
            let (section, data) = section?;
            if section.name()? == "__nih_au" && data.len() == 512 {
                return Ok(data.to_vec());
            }
        }
    }
    bail!("Missing or ambiguous AU metadata in '{}'", binary.display())
}

/// Only register the Cocoa factory in the .component. CLAP and VST3 contain
/// the same executable and can be loaded alongside the AU in the same process.
/// Rename the reserved section header in each slice before signing. The two
/// names have identical lengths, so no data or relocations need to move.
pub fn enable_au_view(binary: &Path) -> Result<()> {
    use goblin::mach::{
        load_command::{CommandVariant, SIZEOF_SECTION_64, SIZEOF_SEGMENT_COMMAND_64},
        Mach, MachO,
    };
    use std::io::{Seek, SeekFrom, Write};

    fn class_list_offset(bytes: &[u8]) -> Result<Option<usize>> {
        let obj = MachO::parse(bytes, 0)?;
        for load in &obj.load_commands {
            let CommandVariant::Segment64(segment) = &load.command else {
                continue;
            };
            if segment.name()? != "__DATA" {
                continue;
            }
            let start = load.offset + SIZEOF_SEGMENT_COMMAND_64;
            for i in 0..segment.nsects as usize {
                let offset = start + i * SIZEOF_SECTION_64;
                let name = bytes
                    .get(offset..offset + 16)
                    .context("Truncated Mach-O section header")?;
                if name == b"__nih_au_classes" {
                    return Ok(Some(offset));
                }
            }
        }
        Ok(None)
    }

    let bytes = fs::read(binary)?;
    let mut file = fs::OpenOptions::new().write(true).open(binary)?;
    let mut activate = |base: usize, slice: &[u8]| -> Result<()> {
        if let Some(offset) = class_list_offset(slice)? {
            file.seek(SeekFrom::Start((base + offset) as u64))?;
            file.write_all(b"__objc_classlist")?;
        }
        Ok(())
    };
    match Mach::parse(&bytes)? {
        Mach::Binary(_) => activate(0, &bytes)?,
        Mach::Fat(fat) => {
            for arch in fat.arches()? {
                activate(arch.offset as usize, arch.slice(&bytes))?;
            }
        }
    }
    Ok(())
}
