//! Turns the output of `hw crash` into function names and lines (`bulb-fw-test crash`).

use std::{fmt, fs, ops::Range, path::Path};

use addr2line::gimli::{self, EndianSlice, LittleEndian};
use bulb_fw_core::crash::crate_path;
use object::{
    Object, ObjectSection, ObjectSymbol, SectionKind, SymbolKind, SymbolMap, SymbolMapName,
};
use sha2::{Digest, Sha256};

/// ROM of the ESP32-C3. Its functions are not in the ELF file.
const ROM: Range<u64> = 0x4000_0000..0x4006_0000;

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
            .rposition(|line| {
                line.strip_prefix("OK ")
                    .unwrap_or(line)
                    .starts_with("crash=")
            })
            .ok_or(if output.trim().is_empty() {
                "the bulb did not answer. After several crashes in a row it waits up to 10 minutes \
                 before it starts again. Press SW1 to start it now"
            } else {
                "there is no `hw crash` response. The firmware may be too old to have one"
            })?;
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
    let name = |address, probe| {
        symbols
            .functions(address, probe)
            .map_err(|err| format!("0x{address:08x}: {err}"))
    };
    let mut frames = Vec::new();
    let calls = match crash.addresses[..] {
        // An exception or a hang starts with where the processor was and what `ra` held there.
        [at, ra, ref calls @ ..] if crash.kind != "panic" => {
            frames.extend(name(at, at)?);
            // `ra` is the only trace of the caller while a function has no stack frame, like those
            // in ROM. Later it repeats the next call, or points back into the function itself.
            let inside = symbols.function_start(at);
            let own = inside.is_some() && symbols.function_start(ra.saturating_sub(1)) == inside;
            if ra != 0 && !own && calls.first() != Some(&ra) {
                frames.extend(name(ra, ra - 1)?);
            }
            calls
        }
        ref calls => calls,
    };
    // Return addresses can already belong to the next line.
    extend_call_frames(&mut frames, calls, crash.kind == "panic", name)?;
    Ok(frames)
}

/// Append resolved call frames, stripping leading `core::panicking::*` frames (including ones
/// inlined into the crashing user function) without dropping the enclosing caller.
fn extend_call_frames<F>(
    frames: &mut Vec<Frame>,
    calls: &[u64],
    mut panicking: bool,
    mut name: F,
) -> Result<(), String>
where
    F: FnMut(u64, u64) -> Result<Vec<Frame>, String>,
{
    for &address in calls {
        for frame in name(address, address.saturating_sub(1))? {
            if panicking && frame.function.starts_with("core::panicking::") {
                continue;
            }
            panicking = false;
            frames.push(frame);
        }
    }
    Ok(())
}

/// The crash in console output and the functions that led to it, on one line.
pub fn one_line(console_output: &str, elf: &Path) -> Result<String, String> {
    let crash = Crash::parse(console_output)?.ok_or("no crash in the record")?;
    let functions: Vec<_> = decode(&crash, elf)?
        .into_iter()
        .map(|frame| frame.function)
        .collect();
    Ok(format!(
        "{} after {:.1} s: {}, in {}",
        crash.kind,
        crash.uptime_ms as f64 / 1_000.0,
        crash.text,
        functions.join(" < ")
    ))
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
    code: Vec<Range<u64>>,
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
                    .filter(|symbol| {
                        !matches!(symbol.kind(), SymbolKind::Section | SymbolKind::Data)
                    })
                    .filter_map(|symbol| {
                        let name = symbol.name().ok()?;
                        (!name.is_empty() && !name.starts_with(".L") && !name.starts_with('$'))
                            .then(|| SymbolMapName::new(symbol.address(), symbol.size(), name))
                    })
                    .collect(),
            ),
            code: elf
                .sections()
                .filter(|section| section.kind() == SectionKind::Text)
                .map(|section| section.address()..section.address() + section.size())
                .collect(),
        })
    }

    /// The symbol whose code contains `probe`.
    fn symbol(&self, probe: u64) -> Option<&SymbolMapName<'a>> {
        // Anywhere else, the nearest symbol has nothing to do with the address.
        let in_code = self.code.iter().any(|section| section.contains(&probe));
        self.names.before(probe).filter(|_| in_code)
    }

    fn function_start(&self, probe: u64) -> Option<u64> {
        self.symbol(probe).map(|symbol| symbol.address())
    }

    /// The function at `probe` and those it is inlined into, innermost first.
    fn functions(&self, address: u64, probe: u64) -> Result<Vec<Frame>, gimli::Error> {
        let unnamed = |function: &str| Frame {
            address,
            function: function.into(),
            place: None,
        };
        let Some(symbol) = self.symbol(probe) else {
            return Ok(vec![unnamed(if ROM.contains(&probe) {
                "(a function in ROM, such as memcpy)"
            } else {
                "(no code at this address)"
            })]);
        };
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
            found.push(unnamed(symbol.name()));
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
    fn reads_the_public_bluetooth_report() {
        let mut record = CrashRecord::new(CrashKind::Exception, 90_061_007, [0x1F; 32]);
        record.push_frame(0x4200_1234);
        record.text.write_str("private").unwrap();
        let board = bulb_fw_sim::VirtualBoard::new().crash(record);
        let public = board.app.diagnostics().crash.unwrap().to_string();
        let mut expected = Crash::parse(&record.to_string()).unwrap().unwrap();
        expected.text = "withheld".into();
        assert_eq!(Crash::parse(&public).unwrap(), Some(expected));
    }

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
        let error = |output| Crash::parse(output).unwrap_err();
        assert!(error("ERR unknown hw subcommand 'crash'").contains("too old"));
        assert!(error("\r\n").contains("Press SW1"));
        assert!(Crash::parse(printed.split_once("CRASH pc").unwrap().0).is_err());

        // Panic text containing `crash=` must not be mistaken for the header line.
        let with_text = format!(
            "OK crash=panic uptime_ms=10 in_a_row=1 build_id={}\n\
             CRASH text failed with crash=bad\n\
             CRASH pc 0x42000010\n",
            "1f".repeat(32)
        );
        let parsed = Crash::parse(&with_text).unwrap().unwrap();
        assert_eq!(parsed.text, "failed with crash=bad");
        assert_eq!(parsed.addresses, vec![0x4200_0010]);
    }

    #[test]
    fn panic_filter_keeps_enclosing_function_and_handles_zero_pc() {
        let mut frames = Vec::new();
        let mut seen_probes = Vec::new();
        extend_call_frames(
            &mut frames,
            &[0x4200_0100, 0x4200_0200, 0],
            true,
            |addr, probe| {
                seen_probes.push((addr, probe));
                Ok(match addr {
                    0x4200_0100 => vec![Frame {
                        address: addr,
                        function: "core::panicking::panic_fmt".into(),
                        place: None,
                    }],
                    0x4200_0200 => vec![
                        Frame {
                            address: addr,
                            function: "core::panicking::panic_bounds_check".into(),
                            place: None,
                        },
                        Frame {
                            address: addr,
                            function: "bulb_fw_core::runtime::step".into(),
                            place: Some("bulb-fw-core/src/runtime.rs:42".into()),
                        },
                    ],
                    _ => vec![Frame {
                        address: addr,
                        function: "(no code at this address)".into(),
                        place: None,
                    }],
                })
            },
        )
        .unwrap();
        assert_eq!(
            seen_probes,
            vec![
                (0x4200_0100, 0x4200_00ff),
                (0x4200_0200, 0x4200_01ff),
                (0, 0)
            ]
        );
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].function, "bulb_fw_core::runtime::step");
        assert_eq!(frames[1].address, 0);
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
