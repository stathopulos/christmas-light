//! Turns the output of `hw crash` into function names and lines (`bulb-fw-test crash`).

use std::{fmt, fs, path::Path};

use addr2line::gimli::{self, EndianSlice, LittleEndian};
use bulb_fw_core::crash::crate_path;
use object::{Object, ObjectSection, ObjectSymbol, SymbolKind, SymbolMap, SymbolMapName};
use sha2::{Digest, Sha256};

/// Functions that run between the failure and the record.
const CRASH_PATH: [&str; 7] = [
    "core::panicking::",
    "ExceptionHandler",
    "_start_trap_rust_hal",
    "_start_trap_rust",
    "_pre_default_start_trap_ret",
    "handle_interrupts",
    "_continue_interrupt_trap",
];

/// What the console prints about one crash.
#[derive(Debug, PartialEq, Eq)]
pub struct Crash {
    pub kind: String,
    pub uptime_ms: u64,
    pub in_a_row: u32,
    /// SHA-256 of the ELF file that crashed, if espflash wrote one into the image.
    pub build_id: Option<String>,
    pub text: String,
    pub addresses: Vec<u64>,
}

impl Crash {
    /// Find the last crash in console output. `None` if the bulb has none.
    pub fn parse(output: &str) -> Result<Option<Self>, String> {
        let lines: Vec<_> = output.lines().map(str::trim).collect();
        let start = lines
            .iter()
            .rposition(|line| line.contains("crash="))
            .ok_or("there is no `hw crash` response. The firmware may be too old to have one")?;
        let field = |name| {
            lines[start]
                .split_whitespace()
                .find_map(|field| field.strip_prefix(name)?.strip_prefix('='))
                .ok_or_else(|| format!("no {name} in {:?}", lines[start]))
        };
        let number = |name| -> Result<u64, String> {
            field(name)?.parse().map_err(|err| format!("{name}: {err}"))
        };
        let kind = field("crash")?;
        if kind == "none" {
            return Ok(None);
        }
        let detail = |offset, name| {
            lines
                .get(start + offset)
                .and_then(|line: &&str| line.strip_prefix("CRASH ")?.strip_prefix(name))
                .map(str::trim)
                .ok_or_else(|| format!("the crash record has no {name:?} line"))
        };
        Ok(Some(Self {
            kind: kind.into(),
            uptime_ms: number("uptime_ms")?,
            in_a_row: number("in_a_row")? as u32,
            build_id: Some(field("build_id")?)
                .filter(|&id| id != "none")
                .map(Into::into),
            text: detail(1, "text")?.into(),
            addresses: detail(2, "pc")?
                .split_whitespace()
                .map(|pc| u64::from_str_radix(pc.trim_start_matches("0x"), 16))
                .collect::<Result<_, _>>()
                .map_err(|err| format!("addresses: {err}"))?,
        }))
    }
}

/// One function on the way to the crash. Inlined functions have their own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub address: u64,
    pub function: String,
    /// Source file and line.
    pub place: Option<String>,
}

impl fmt::Display for Frame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "0x{:08x} {}", self.address, self.function)?;
        match &self.place {
            Some(place) => write!(f, "\n             at {place}"),
            None => Ok(()),
        }
    }
}

/// Name the functions that led to `crash`, innermost first. Fails if `elf` is another build,
/// because the names would be wrong.
pub fn decode(crash: &Crash, elf: &Path) -> Result<Vec<Frame>, String> {
    let bytes = fs::read(elf).map_err(|err| format!("{}: {err}", elf.display()))?;
    let given: String = Sha256::digest(&bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    match crash.build_id.as_deref() {
        Some(id) if id == given => {}
        Some(id) => {
            return Err(format!(
                "WRONG FIRMWARE: build {id} crashed, but {} is build {given}",
                elf.display()
            ))
        }
        None => {
            return Err(
                "the record has no build ID, so nothing shows which firmware.elf matches it. \
                 Package the image with espflash 4.4 or newer"
                    .into(),
            )
        }
    }

    let symbols = Symbols::read(&bytes).map_err(|err| format!("{}: {err}", elf.display()))?;
    let mut frames = Vec::new();
    let mut handling = true;
    for (i, &address) in crash.addresses.iter().enumerate() {
        // An exception or a hang starts with the place itself. All others are return addresses,
        // which can already belong to the next line.
        let place = i == 0 && crash.kind != "panic";
        let functions = symbols
            .functions(address, if place { address } else { address - 1 })
            .map_err(|err| format!("0x{address:08x}: {err}"))?;
        handling &= place
            || functions.iter().any(|frame| {
                CRASH_PATH
                    .iter()
                    .any(|name| frame.function.starts_with(name))
            });
        if place || !handling {
            frames.extend(functions);
        }
    }
    Ok(frames)
}

/// Whether the processor was waiting for an interrupt.
pub fn is_idle(frames: &[Frame]) -> bool {
    frames
        .first()
        .is_some_and(|frame| frame.function.ends_with("::wait_for_interrupt"))
}

/// Debug information of an ELF file.
struct Symbols<'a> {
    lines: addr2line::Context<EndianSlice<'a, LittleEndian>>,
    names: SymbolMap<SymbolMapName<'a>>,
}

impl<'a> Symbols<'a> {
    fn read(elf: &'a [u8]) -> Result<Self, Box<dyn std::error::Error>> {
        let elf = object::File::parse(elf)?;
        let dwarf = gimli::Dwarf::load(|id| {
            let section = elf.section_by_name(id.name());
            let data = section.map_or(Ok(&[][..]), |section| section.data())?;
            Ok::<_, object::Error>(EndianSlice::new(data, LittleEndian))
        })?;
        Ok(Self {
            lines: addr2line::Context::from_dwarf(dwarf)?,
            names: SymbolMap::new(
                elf.symbols()
                    .filter(|symbol| symbol.kind() != SymbolKind::Section)
                    .filter_map(|symbol| {
                        let name = symbol.name().ok()?;
                        (!name.is_empty() && !name.starts_with(".L"))
                            .then(|| SymbolMapName::new(symbol.address(), symbol.size(), name))
                    })
                    .collect(),
            ),
        })
    }

    /// The function at `probe` and those it is inlined into, innermost first.
    fn functions(&self, address: u64, probe: u64) -> Result<Vec<Frame>, gimli::Error> {
        let mut found = Vec::new();
        let mut frames = self.lines.find_frames(probe).skip_all_loads()?;
        while let Some(frame) = frames.next()? {
            let Some(function) = frame.function else {
                continue;
            };
            found.push(Frame {
                address,
                function: function.demangle()?.into_owned(),
                place: frame.location.and_then(|at| {
                    let file = crate_path(at.file?);
                    Some(at.line.map_or(file.into(), |line| format!("{file}:{line}")))
                }),
            });
        }
        if found.is_empty() {
            let name = self
                .names
                .before(probe)
                .map_or("unknown", |name| name.name());
            found.push(Frame {
                address,
                function: name.into(),
                place: None,
            });
        }
        Ok(found)
    }
}

/// Print the crash in `console_output` with names from the `firmware.elf` in `firmware`.
pub fn print(console_output: &str, firmware: &Path) -> Result<(), String> {
    let Some(crash) = Crash::parse(console_output)? else {
        println!("The bulb has not recorded a crash.");
        return Ok(());
    };
    let frames = decode(&crash, &firmware.join("firmware.elf"))?;
    println!(
        "{} after {:.1} s: {}",
        crash.kind,
        crash.uptime_ms as f64 / 1_000.0,
        crash.text
    );
    if crash.in_a_row > 1 {
        println!("It was crash number {} in a row.", crash.in_a_row);
    }
    for frame in &frames {
        println!("  {frame}");
    }
    if crash.kind == "hang" && is_idle(&frames) {
        println!(
            "The processor had nothing to do, so the main loop was waiting for something, such as \
             a lock. The record cannot tell for what."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bulb_fw_core::{CrashKind, CrashRecord};
    use std::fmt::Write;

    #[test]
    fn reads_what_the_console_prints() {
        let mut record = CrashRecord::new(CrashKind::Exception, 90_061_007, [0x1F; 32]);
        record.push_frame(0x4200_1234);
        record.push_frame(0x4038_0002);
        record.text.write_str("[ProCpu] a=b crashed").unwrap();
        let printed = format!("noise\r\nOK {record}\r\n");
        let crash = Crash {
            kind: "exception".into(),
            uptime_ms: 90_061_007,
            in_a_row: 1,
            build_id: Some("1f".repeat(32)),
            text: "[ProCpu] a=b crashed".into(),
            addresses: vec![0x4200_1234, 0x4038_0002],
        };
        assert_eq!(Crash::parse(&printed), Ok(Some(crash)));
        assert_eq!(Crash::parse("OK crash=none\r\n"), Ok(None));
        assert!(Crash::parse("ERR unknown hw subcommand 'crash'").is_err());
        assert!(Crash::parse(printed.split_once("CRASH pc").unwrap().0).is_err());
    }

    #[test]
    fn refuses_another_build() {
        let elf = std::env::temp_dir().join(format!("bulb-fw-test-elf-{}", std::process::id()));
        fs::write(&elf, "not the ELF file that crashed").unwrap();
        let decode_as = |build_id| {
            let record = CrashRecord::new(CrashKind::Panic, 0, build_id);
            let crash = Crash::parse(&record.to_string()).unwrap().unwrap();
            decode(&crash, &elf).unwrap_err()
        };
        assert!(decode_as([1; 32]).starts_with("WRONG FIRMWARE"));
        assert!(decode_as([0; 32]).contains("no build ID"));
        let digest = Sha256::digest(fs::read(&elf).unwrap()).into();
        assert!(!decode_as(digest).contains("WRONG FIRMWARE"));
        fs::remove_file(elf).unwrap();
    }
}
