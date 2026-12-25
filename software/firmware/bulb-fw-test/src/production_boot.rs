//! Boots the exact production image in QEMU until its main loop drives the LEDs (`QEMU-01`).
//!
//! QEMU has no working model of the LED controller (SPI2 with DMA), the battery ADC, the USB
//! console, the Bluetooth core or the pins. On its own the image waits forever for its first LED
//! transfer. This runner is attached as QEMU's debugger. It stops at every access to those
//! registers and answers it from the small models in [`Board`], so the image itself needs no test
//! code.
//!
//! `docs/firmware.md` lists the parts of the image that still never run here.

use std::{
    collections::BTreeMap,
    env,
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    ops::Range,
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver, RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};

use bulb_core::hardware::pins;
use bulb_core::{Rgbw, LED_COUNT};
use bulb_fw_core::{decode_and_verify_spi_waveform, NorFlash, StorageManager};
use bulb_fw_sim::VirtualNorFlash;

use crate::elf_audit;
use crate::qemu_suite::{prepare_4mb_flash_image, validate_bootloader_log, TempFileGuard};

/// Espressif's closed-source radio calibration. It adjusts analog circuits until measurements of
/// them look right, and there is nothing to measure here. It is the only code that is skipped.
const RF_CALIBRATION: &str = "register_chipv7_phy";
const READY_BANNER: &str = "[christmas-bulb] ESP32-C3 Rev A ready";
/// First line that `esp-backtrace` prints for a panic or a CPU exception.
const PANIC_BANNER: &str = "= PANIC =";
/// Four seconds of the main loop, with several battery samples and the first save to flash.
const LIT_FRAMES: u32 = 240;
/// The `bulb_cfg` partition, where that save goes.
const SETTINGS: Range<usize> = 0x3F_0000..0x40_0000;
/// A good run reaches [`LIT_FRAMES`] after about 13,000 stops, however slow the computer is.
const STOP_LIMIT: u32 = 100_000;
/// Longest wait for the next stop. The firmware normally uses a modelled register in every LED
/// frame, 60 times a second. Once the watchdog is on, a hang ends in a reset well before this.
const QUIET_LIMIT: Duration = Duration::from_secs(90);
/// Overall wall-clock cap so a standby or slow-tick regression cannot hang CI for hours.
const TOTAL_LIMIT: Duration = Duration::from_secs(180);
/// The panic handler never pauses for this long, and loops forever after its backtrace.
const PANIC_PAUSE: Duration = Duration::from_secs(2);
const REPLY_LIMIT: Duration = Duration::from_secs(30);

const RESET_VECTOR: u32 = 0x4000_0000;
/// Low bits of this register say why the chip was last reset.
const RESET_REASON: u32 = 0x6000_8038;
const WATCHDOG_RESET: u32 = 8;

const GPIO: u32 = 0x6000_4000;
const SPI2: u32 = 0x6002_4000;
const BLUETOOTH: u32 = 0x6003_1000;
const GDMA: u32 = 0x6003_F000;
const ADC: u32 = 0x6004_0000;
const USB: u32 = 0x6004_3000;
/// Registers that [`Board`] answers for.
const MODELLED: [Range<u32>; 6] = [
    GPIO..GPIO + 0x40,
    SPI2..SPI2 + 0x1000,
    BLUETOOTH..BLUETOOTH + 0x1000,
    GDMA..GDMA + 0x1000,
    ADC..ADC + 0x1000,
    USB..USB + 0x1000,
];
/// Radio and analog registers without a device in QEMU, which reads them as a fixed value. Reads
/// stop here only so that a failure can name the register the firmware was waiting for.
const UNMODELLED: [Range<u32>; 5] = [
    0x6000_5000..0x6000_8000,
    0x6000_9000..0x6001_0000,
    0x6001_1000..0x6001_F000,
    0x6002_5000..0x6002_B000,
    0x6003_2000..0x6003_A000,
];

const GPIO_OUT: u32 = GPIO + 0x04;
const GPIO_ENABLE: u32 = GPIO + 0x20;
const GPIO_IN: u32 = GPIO + 0x3C;
const BOOST_PIN: u32 = 1 << pins::BOOST_EN;
const BUTTON_PIN: u32 = 1 << pins::BUTTON_SW1;

const SPI_COMMAND: u32 = SPI2;
const SPI_UPDATE: u32 = 1 << 23;
const SPI_START: u32 = 1 << 24;
const SPI_CTRL: u32 = SPI2 + 0x08;
const SPI_WR_BIT_ORDER: u32 = 1 << 26;
const SPI_CLOCK: u32 = SPI2 + 0x0C;
const SPI_USER: u32 = SPI2 + 0x10;
const SPI_USR_MOSI: u32 = 1 << 27;
const SPI_DATA_BITS: u32 = SPI2 + 0x1C;
const SPI_DMA_CONF: u32 = SPI2 + 0x30;
const SPI_DMA_TX_ENA: u32 = 1 << 28;
const APB_HZ: u32 = 80_000_000;

/// Out-link and peripheral select registers of each channel.
const DMA_CHANNELS: [(u32, u32); 3] = [
    (GDMA + 0xE0, GDMA + 0x100),
    (GDMA + 0x1A0, GDMA + 0x1C0),
    (GDMA + 0x260, GDMA + 0x280),
];
const DMA_UNASSIGNED: u32 = 0x3F;
const DMA_SPI2: u32 = 0;
const DMA_LINK_START: u32 = 1 << 21;
const DMA_TX_DONE: u32 = 1 << 3 | 1 << 4 | 1 << 8;

const ADC_SAMPLE: u32 = ADC + 0x20;
const ADC_DATA: u32 = ADC + 0x2C;
const ADC_INTERRUPTS: u32 = ADC + 0x44;
/// ADC1 is selected, and the conversion starts.
const ADC1_START: u32 = 1 << 31 | 1 << 29;
const ADC1_DONE: u32 = 1 << 31;
const BATTERY_CHANNEL: u32 = pins::VBATT_ADC as u32;
/// A cell at 4 V behind the divider, with the calibration in QEMU's eFuses.
const BATTERY_CODE: u32 = 2_950;

const USB_FIFO: u32 = USB;
const USB_CONFIG: u32 = USB + 0x04;
const USB_FIFO_HAS_ROOM: u32 = 1 << 1;

const BLUETOOTH_CONTROL: u32 = BLUETOOTH;
const BLUETOOTH_VERSION: u32 = BLUETOOTH + 0x04;
const BLUETOOTH_CLOCK: u32 = BLUETOOTH + 0x1C;
/// When the core should raise an interrupt to start the next radio event.
const BLUETOOTH_NEXT_EVENT: u32 = BLUETOOTH + 0xEC;
/// The reset bit of the control register and the sample bit of the clock clear themselves.
const BLUETOOTH_BUSY: u32 = 1 << 31;

/// Writing to the first register clears those bits in the second.
const CLEARS: [(u32, u32); 6] = [
    (GPIO_OUT + 8, GPIO_OUT),
    (GPIO_ENABLE + 8, GPIO_ENABLE),
    (GDMA + 0x0C, GDMA),
    (GDMA + 0x1C, GDMA + 0x10),
    (GDMA + 0x2C, GDMA + 0x20),
    (ADC + 0x4C, ADC_INTERRUPTS),
];

/// The peripherals QEMU leaves out, and what the firmware has done with them so far. A register
/// without special behavior reads back what was last written to it.
struct Board {
    registers: BTreeMap<u32, u32>,
    console: String,
    lit_frames: u32,
    advertising: bool,
}

impl Board {
    fn new() -> Self {
        let unassigned = DMA_CHANNELS.map(|(_, peripheral)| (peripheral, DMA_UNASSIGNED));
        Self {
            registers: unassigned.into(),
            console: String::new(),
            lit_frames: 0,
            advertising: false,
        }
    }

    fn register(&mut self, address: u32) -> &mut u32 {
        self.registers.entry(address).or_default()
    }

    fn read(&mut self, address: u32) -> u32 {
        match address {
            // SW1 is not pressed, so its pull-up holds the pin high.
            GPIO_IN => self.driven_pins() | BUTTON_PIN,
            USB_CONFIG => USB_FIFO_HAS_ROOM,
            // The controller library stops if it finds another version.
            BLUETOOTH_VERSION => 0x0900_1B00,
            _ => *self.register(address),
        }
    }

    fn write(
        &mut self,
        address: u32,
        value: u32,
        memory: &mut dyn FnMut(u32, u32) -> Result<Vec<u8>, String>,
    ) -> Result<(), String> {
        if let Some((_, flags)) = CLEARS.iter().find(|(clear, _)| *clear == address) {
            *self.register(*flags) &= !value;
            return Ok(());
        }
        *self.register(address) = value;
        match address {
            _ if address == GPIO_OUT + 4 || address == GPIO_ENABLE + 4 => {
                *self.register(address - 4) |= value;
            }
            SPI_COMMAND => {
                if value & SPI_START != 0 {
                    self.transfer(memory)?;
                }
                *self.register(address) &= !(SPI_UPDATE | SPI_START);
            }
            ADC_SAMPLE if value & ADC1_START == ADC1_START => {
                let battery = value >> 25 & 0xF == BATTERY_CHANNEL;
                *self.register(ADC_DATA) = if battery { BATTERY_CODE } else { 0 };
                *self.register(ADC_INTERRUPTS) |= ADC1_DONE;
            }
            USB_FIFO => self.console.push(value as u8 as char),
            BLUETOOTH_CONTROL | BLUETOOTH_CLOCK => *self.register(address) &= !BLUETOOTH_BUSY,
            BLUETOOTH_NEXT_EVENT => self.advertising = true,
            _ => {}
        }
        Ok(())
    }

    /// Output pins that are high.
    fn driven_pins(&mut self) -> u32 {
        *self.register(GPIO_OUT) & *self.register(GPIO_ENABLE)
    }

    fn boost_on(&mut self) -> bool {
        self.driven_pins() & BOOST_PIN != 0
    }

    /// Send what the DMA was given over SPI2, and check it as the LEDs would.
    fn transfer(
        &mut self,
        memory: &mut dyn FnMut(u32, u32) -> Result<Vec<u8>, String>,
    ) -> Result<(), String> {
        if self.read(SPI_DMA_CONF) & SPI_DMA_TX_ENA == 0 {
            return Err("SPI2 started a transfer without TX DMA enabled (DMA_CONF[28])".into());
        }
        if self.read(SPI_USER) & SPI_USR_MOSI == 0 {
            return Err("SPI2 started a transfer without MOSI enabled (USER[27])".into());
        }
        if self.read(SPI_CTRL) & SPI_WR_BIT_ORDER != 0 {
            return Err(
                "SPI2 is configured for LSB-first order instead of MSB-first (CTRL[26])".into(),
            );
        }
        let bytes = ((self.read(SPI_DATA_BITS) & 0x3_FFFF) + 1) / 8;
        let channel = DMA_CHANNELS.iter().position(|&(link, peripheral)| {
            self.read(peripheral) & 0x3F == DMA_SPI2 && self.read(link) & DMA_LINK_START != 0
        });
        let channel = channel.ok_or("SPI2 was started without a DMA channel to feed it")?;
        let (link, _) = DMA_CHANNELS[channel];

        let mut data = Vec::new();
        let mut descriptor = 0x3FC0_0000 | (self.read(link) & 0xF_FFFF);
        while data.len() < bytes as usize {
            let raw = memory(descriptor, 12)?;
            let word = |i: usize| u32::from_le_bytes(raw[i * 4..][..4].try_into().unwrap());
            let (control, buffer, next) = (word(0), word(1), word(2));
            let length = control >> 12 & 0xFFF;
            let owned_by_dma = control >> 31 != 0;
            if !owned_by_dma || length == 0 {
                return Err(format!(
                    "the DMA would stop at the descriptor {control:#010x} at {descriptor:#x}, \
                     after {} of {bytes} bytes",
                    data.len()
                ));
            }
            data.extend(memory(buffer, length)?);
            descriptor = next;
        }
        data.truncate(bytes as usize);
        *self.register(link) &= !DMA_LINK_START;
        *self.register(GDMA + channel as u32 * 0x10) |= DMA_TX_DONE;

        // Zeros hold the data line low while the LED supply starts or stops.
        if data.iter().any(|&byte| byte != 0) {
            let clock = self.read(SPI_CLOCK);
            let divider = if clock >> 31 != 0 {
                1
            } else {
                ((clock >> 18 & 0xF) + 1) * ((clock >> 12 & 0x3F) + 1)
            };
            let sent = decode_and_verify_spi_waveform(&data, APB_HZ / divider)
                .map_err(|err| format!("the LEDs would reject a frame: {err:?}"))?;
            let lit = self.boost_on() && sent.leds != [Rgbw::BLACK; LED_COUNT];
            self.lit_frames += u32::from(lit);
        }
        Ok(())
    }

    fn running(&self) -> bool {
        self.lit_frames >= LIT_FRAMES && self.advertising && self.console.contains(READY_BANNER)
    }

    fn panicked(&self) -> bool {
        self.console.contains(PANIC_BANNER)
    }

    fn progress(&mut self) -> String {
        let not = |done| if done { "" } else { "not " };
        format!(
            "USB console {}ready, Bluetooth {}advertising, LED supply {}on, {} lit LED frames",
            not(self.console.contains(READY_BANNER)),
            not(self.advertising),
            not(self.boost_on()),
            self.lit_frames
        )
    }
}

/// `x0` to `x31`, then the program counter.
type Registers = [u32; 33];
const RA: usize = 1;
const FP: usize = 8;
const A0: usize = 10;
const PC: usize = 32;

/// A load or store.
#[derive(Debug, PartialEq)]
struct Access {
    store: bool,
    whole_register: bool,
    register: usize,
    address: u32,
    instruction_bytes: u32,
}

impl Access {
    fn decode(instruction: u32, registers: &Registers) -> Option<Self> {
        let field = |shift: u32, bits: u32| instruction >> shift & ((1 << bits) - 1);
        let (store, register, base, offset, instruction_bytes) = match field(0, 2) {
            3 => match field(2, 5) {
                0b00000 => (false, field(7, 5), field(15, 5), field(20, 12), 4),
                0b01000 => {
                    let offset = field(25, 7) << 5 | field(7, 5);
                    (true, field(20, 5), field(15, 5), offset, 4)
                }
                _ => return None,
            },
            // c.lw and c.sw
            0 if matches!(field(13, 3), 2 | 6) => {
                let offset = field(10, 3) << 3 | field(6, 1) << 2 | field(5, 1) << 6;
                (
                    field(13, 3) == 6,
                    8 + field(2, 3),
                    8 + field(7, 3),
                    offset,
                    2,
                )
            }
            _ => return None,
        };
        // Offsets are signed, and the short ones never reach the sign bit.
        let offset = (offset << 20) as i32 >> 20;
        Some(Self {
            store,
            whole_register: instruction_bytes == 2 || field(12, 3) == 2,
            register: register as usize,
            address: registers[base as usize].wrapping_add_signed(offset),
            instruction_bytes,
        })
    }
}

/// Function addresses and names, in order, from the ELF that belongs to the image.
struct Symbols(Vec<(u32, String)>);

impl Symbols {
    fn load(elf: &Path) -> Result<Self, String> {
        let nm = Path::new(&elf_audit::find_llvm_size()?).with_file_name("llvm-nm");
        let output = Command::new(&nm)
            .args(["--demangle", "--defined-only"])
            .arg(elf)
            .output()
            .map_err(|err| format!("failed to run {}: {err}", nm.display()))?;
        if !output.status.success() {
            let error = String::from_utf8_lossy(&output.stderr);
            return Err(format!("llvm-nm failed: {}", error.trim()));
        }
        Ok(Self::parse(&String::from_utf8_lossy(&output.stdout)))
    }

    fn parse(nm: &str) -> Self {
        let function = |line: &str| {
            let (address, rest) = line.split_once(' ')?;
            let name = rest.strip_prefix(['t', 'T'])?.trim();
            let address = u32::from_str_radix(address, 16).ok()?;
            (!name.starts_with('.')).then(|| (address, name.to_string()))
        };
        let mut functions: Vec<_> = nm.lines().filter_map(function).collect();
        functions.sort();
        Self(functions)
    }

    fn address(&self, name: &str) -> Result<u32, String> {
        self.0
            .iter()
            .find_map(|(address, symbol)| (symbol == name).then_some(*address))
            .ok_or_else(|| format!("firmware.elf has no function {name}"))
    }

    fn describe(&self, address: u32) -> String {
        let after = self.0.partition_point(|(start, _)| *start <= address);
        match self.0[..after].last() {
            _ if (0x4000_0000..0x4006_0000).contains(&address) => format!("{address:#x} in ROM"),
            Some((start, name)) => format!("{address:#x} {name}+{:#x}", address - start),
            None => format!("{address:#x}"),
        }
    }
}

/// QEMU with this process attached as its debugger over standard input and output.
struct Emulator {
    child: Child,
    /// Kills QEMU if this process is killed first. QEMU ignores the closed pipes and Ctrl-C.
    guard: Child,
    input: ChildStdin,
    output: Receiver<Vec<u8>>,
    received: Vec<u8>,
    /// Commands sent whose `OK` is still to come.
    unconfirmed: usize,
    /// Instructions that accessed a peripheral, by address.
    instructions: BTreeMap<u32, u32>,
    flash: File,
    /// Registers of the CPU before each reset.
    resets: File,
    uart: File,
}

impl Drop for Emulator {
    fn drop(&mut self) {
        for child in [&mut self.guard, &mut self.child] {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Emulator {
    fn spawn(qemu_bin: &Path, merged_bin: &Path) -> Result<Self, String> {
        let [flash, resets, uart] = ["flash.bin", "resets.log", "uart.log"].map(|name| {
            let id = std::process::id();
            TempFileGuard(env::temp_dir().join(format!("bulb-fw-test-production-{id}-{name}")))
        });
        prepare_4mb_flash_image(merged_bin, &flash.0)?;
        let open = |file: &TempFileGuard| {
            let mut options = OpenOptions::new();
            options.read(true).write(true).create(true).truncate(false);
            options
                .open(&file.0)
                .map_err(|err| format!("failed to open {}: {err}", file.0.display()))
        };
        let files = [open(&flash)?, open(&resets)?, open(&uart)?];

        let mut command = Command::new(qemu_bin);
        command
            .args(["-M", "esp32c3", "-display", "none", "-monitor", "none"])
            .args(["-gdb", "stdio", "-S"])
            // Tie the clock to the instruction count, so a slow computer cannot cause timeouts.
            .args(["-icount", "shift=3"])
            .args(["-d", "cpu_reset", "-D"])
            .arg(&resets.0)
            .arg("-serial")
            .arg(format!("file:{}", uart.0.display()))
            .arg("-drive")
            .arg(format!("file={},if=mtd,format=raw", flash.0.display()));
        if cfg!(target_os = "macos") {
            // Without this, QEMU 9.2 hangs on Apple silicon when it reaches a watched address.
            command.args(["-accel", "tcg,split-wx=on"]);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|err| format!("failed to launch {}: {err}", qemu_bin.display()))?;
        let guard = Command::new("sh")
            .args(["-c", "trap '' HUP INT TERM; read _; kill -9 $0"])
            .arg(child.id().to_string())
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|err| {
                let _ = child.kill();
                format!("failed to run sh: {err}")
            })?;

        let input = child.stdin.take().expect("stdin is piped");
        let mut stdout = child.stdout.take().expect("stdout is piped");
        let (sender, output) = mpsc::channel();
        thread::spawn(move || {
            let mut chunk = [0; 4096];
            while let Ok(n @ 1..) = stdout.read(&mut chunk) {
                if sender.send(chunk[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        let [flash_file, resets_file, uart_file] = files;
        let mut emulator = Self {
            child,
            guard,
            input,
            output,
            received: Vec::new(),
            unconfirmed: 0,
            instructions: BTreeMap::new(),
            flash: flash_file,
            resets: resets_file,
            uart: uart_file,
        };
        // Once QEMU answers, it has opened its files. They lose their names here, so that nothing
        // is left behind however this process ends.
        emulator.request("?")?;
        Ok(emulator)
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.input
            .write_all(bytes)
            .and_then(|()| self.input.flush())
            .map_err(|err| format!("lost the connection to QEMU: {err}"))
    }

    fn send(&mut self, packet: &str) -> Result<(), String> {
        let checksum = packet.bytes().fold(0u8, |sum, byte| sum.wrapping_add(byte));
        self.write(format!("${packet}#{checksum:02x}").as_bytes())
    }

    /// The next packet, or `None` if there is none in time. QEMU needs no acknowledgement.
    fn receive(&mut self, limit: Duration) -> Result<Option<String>, String> {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(start) = self.received.iter().position(|&b| b == b'$') {
                if let Some(rel_end) = self.received[start + 1..].iter().position(|&b| b == b'#') {
                    let end = start + 1 + rel_end;
                    if self.received.len() >= end + 3 {
                        let packet = String::from_utf8_lossy(&self.received[start + 1..end]);
                        let packet = packet.into_owned();
                        self.received.drain(..end + 3);
                        if self.unconfirmed == 0 {
                            return Ok(Some(packet));
                        }
                        self.unconfirmed -= 1;
                        if packet != "OK" {
                            return Err(format!("QEMU refused a command: {packet:?}"));
                        }
                        continue;
                    }
                }
            }
            let left = deadline.saturating_duration_since(Instant::now());
            match self.output.recv_timeout(left) {
                Ok(bytes) => self.received.extend(bytes),
                Err(RecvTimeoutError::Timeout) => return Ok(None),
                Err(RecvTimeoutError::Disconnected) => return Err("QEMU exited".into()),
            }
        }
    }

    fn request(&mut self, packet: &str) -> Result<String, String> {
        self.send(packet)?;
        self.receive(REPLY_LIMIT)?
            .ok_or_else(|| format!("QEMU did not answer the debugger request {packet:?}"))
    }

    /// Send a command that QEMU answers with `OK`, which the next [`Self::receive`] checks.
    fn command(&mut self, packet: &str) -> Result<(), String> {
        self.send(packet)?;
        self.unconfirmed += 1;
        Ok(())
    }

    fn registers(&mut self) -> Result<Registers, String> {
        let bytes = parse_hex(&self.request("g")?)?;
        let mut registers = [0; 33];
        if bytes.len() < registers.len() * 4 {
            return Err(format!(
                "QEMU returned {} register bytes, expected at least {}",
                bytes.len(),
                registers.len() * 4
            ));
        }
        for (register, word) in registers.iter_mut().zip(bytes.as_chunks().0) {
            *register = u32::from_le_bytes(*word);
        }
        Ok(registers)
    }

    fn set_register(&mut self, index: usize, value: u32) -> Result<(), String> {
        self.command(&format!("P{index:x}={:08x}", value.swap_bytes()))
    }

    fn memory(&mut self, address: u32, len: u32) -> Result<Vec<u8>, String> {
        let reply = self.request(&format!("m{address:x},{len:x}"))?;
        parse_hex(&reply)
            .ok()
            .filter(|bytes| bytes.len() == len as usize)
            .ok_or_else(|| format!("no memory at {address:#x}, needed for {len} bytes"))
    }

    fn word(&mut self, address: u32) -> Result<u32, String> {
        let bytes = self.memory(address, 4)?;
        Ok(u32::from_le_bytes(bytes.try_into().unwrap()))
    }

    /// Carry out the access that QEMU stopped in front of. Returns the address and the value if it
    /// was a read.
    fn perform_access(
        &mut self,
        board: &mut Board,
        registers: &Registers,
    ) -> Result<Option<(u32, u32)>, String> {
        let instruction = match self.instructions.get(&registers[PC]) {
            Some(&instruction) => instruction,
            None => self.word(registers[PC])?,
        };
        self.instructions.insert(registers[PC], instruction);
        let access = Access::decode(instruction, registers)
            .ok_or_else(|| format!("cannot decode the peripheral access {instruction:#010x}"))?;
        let address = access.address;
        if let Some(block) = UNMODELLED.iter().find(|block| block.contains(&address)) {
            self.command(&format!("z3,{:x},{:x}", block.start, block.len()))?;
            self.request("s")?;
            self.command(&format!("Z3,{:x},{:x}", block.start, block.len()))?;
            return Ok(Some((address, self.registers()?[access.register])));
        }
        if !access.whole_register {
            return Err(format!("the model has no partial access to {address:#x}"));
        }
        let read = if access.store {
            let value = registers[access.register];
            board.write(address, value, &mut |address, len| {
                self.memory(address, len)
            })?;
            None
        } else {
            let value = board.read(address);
            if access.register != 0 {
                self.set_register(access.register, value)?;
            }
            Some((address, value))
        };
        self.set_register(PC, registers[PC] + access.instruction_bytes)?;
        Ok(read)
    }

    /// The current function and its callers, found through the frame pointers.
    fn backtrace(&mut self, registers: &Registers, symbols: &Symbols) -> String {
        let mut returns = vec![registers[RA]];
        let mut frame = registers[FP];
        while returns.len() < 12 && (0x3FC8_0000..0x3FCE_0000).contains(&frame) {
            let (Ok(address), Ok(caller)) = (self.word(frame - 4), self.word(frame - 8)) else {
                break;
            };
            returns.push(address);
            if caller <= frame {
                break;
            }
            frame = caller;
        }
        returns.dedup();
        let calls: Vec<_> = returns
            .into_iter()
            .filter(|&address| address != 0)
            // The call is just before the address it returns to.
            .map(|address| symbols.describe(address.saturating_sub(4)))
            .collect();
        let current = symbols.describe(registers[PC]);
        format!("{current}, called from {}", calls.join(" < "))
    }
}

fn read_all(file: &mut File) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    file.seek(SeekFrom::Start(0))
        .and_then(|_| file.read_to_end(&mut bytes))
        .map_err(|err| format!("failed to read one of QEMU's files: {err}"))?;
    Ok(bytes)
}

/// The last register dump in QEMU's `cpu_reset` log, such as `pc 42010090 x0/zero 00000000`.
fn registers_before_reset(log: &str) -> Registers {
    let mut registers = [0; 33];
    let mut words = log.split_whitespace();
    while let Some(name) = words.next() {
        let index = match name.split_once('/') {
            Some((number, _)) => number.strip_prefix('x').and_then(|n| n.parse().ok()),
            None => (name == "pc").then_some(PC),
        };
        if let Some(register) = index.and_then(|index: usize| registers.get_mut(index)) {
            let value = words.next().unwrap_or_default();
            *register = u32::from_str_radix(value, 16).unwrap_or_default();
        }
    }
    registers
}

fn parse_hex(text: &str) -> Result<Vec<u8>, String> {
    (0..text.len())
        .step_by(2)
        .map(|i| {
            text.get(i..i + 2)
                .and_then(|byte| u8::from_str_radix(byte, 16).ok())
                .ok_or_else(|| format!("unexpected answer from QEMU: {text:?}"))
        })
        .collect()
}

/// The panic message on one line, with names for the addresses in its backtrace.
fn describe_panic(console: &str, symbols: &Symbols) -> String {
    let message = console.split(PANIC_BANNER).last().unwrap_or_default();
    let mut lines: Vec<_> = message
        .lines()
        .map(|line| line.trim_matches(['=', ' ', '\r']))
        .filter(|line| !line.is_empty() && !line.starts_with('\u{1b}'))
        .map(|line| {
            let address = line.strip_prefix("0x");
            match address.and_then(|hex| u32::from_str_radix(hex, 16).ok()) {
                Some(address) => symbols.describe(address),
                None => line.to_string(),
            }
        })
        .collect();
    lines.dedup();
    lines.join(" | ")
}

/// Run `merged.bin` from the `firmware` directory until its main loop has lit the LEDs for
/// [`LIT_FRAMES`]. A panic, exception, reset or hang before that is an error.
pub fn run(qemu_bin: &Path, firmware: &Path) -> Result<String, String> {
    let symbols = Symbols::load(&firmware.join("firmware.elf"))?;
    let entry = symbols.address("_start")?;
    let rf_calibration = symbols.address(RF_CALIBRATION)?;

    let mut qemu = Emulator::spawn(qemu_bin, &firmware.join("merged.bin"))?;
    qemu.command(&format!("Z0,{entry:x},2"))?;
    qemu.send("c")?;
    let entered = qemu.receive(QUIET_LIMIT)?.is_some();
    validate_bootloader_log(&String::from_utf8_lossy(&read_all(&mut qemu.uart)?))?;
    if !entered {
        return Err("the bootloader never started the application".into());
    }
    qemu.command(&format!("z0,{entry:x},2"))?;
    qemu.command(&format!("Z0,{rf_calibration:x},2"))?;
    qemu.command(&format!("Z0,{RESET_VECTOR:x},2"))?;
    for block in MODELLED {
        qemu.command(&format!("Z4,{:x},{:x}", block.start, block.len()))?;
    }
    for block in UNMODELLED {
        qemu.command(&format!("Z3,{:x},{:x}", block.start, block.len()))?;
    }

    let mut board = Board::new();
    let mut last_read = None;
    let mut stops = 0;
    let overall_deadline = Instant::now() + TOTAL_LIMIT;
    let (problem, registers) = loop {
        if board.running() {
            break (None, [0; 33]);
        }
        if stops == STOP_LIMIT {
            let problem = format!("it was not up and running after {stops} register accesses");
            break (Some(problem), qemu.registers()?);
        }
        let remaining = overall_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            let problem = format!(
                "it did not reach the main loop within {} s",
                TOTAL_LIMIT.as_secs()
            );
            break (Some(problem), qemu.registers()?);
        }
        stops += 1;
        qemu.send("c")?;
        let step_limit = if board.panicked() {
            PANIC_PAUSE
        } else {
            QUIET_LIMIT
        };
        let limit = step_limit.min(remaining);
        let Some(stop) = qemu.receive(limit)? else {
            // Only ever interrupt QEMU to give up. If the firmware reaches a watched register at
            // the same moment, QEMU 9.2 aborts when it is told to go on.
            qemu.write(&[0x03])?;
            qemu.receive(REPLY_LIMIT)?.ok_or("QEMU did not stop")?;
            let problem = if Instant::now() >= overall_deadline {
                format!(
                    "it did not reach the main loop within {} s",
                    TOTAL_LIMIT.as_secs()
                )
            } else {
                format!("it hung for {} s", step_limit.as_secs())
            };
            break (Some(problem), qemu.registers()?);
        };
        let registers = qemu.registers()?;
        let at = registers[PC];
        if stop.contains("watch:") {
            let read = qemu
                .perform_access(&mut board, &registers)
                .map_err(|err| format!("{err}, at {}", symbols.describe(at)))?;
            last_read = read.or(last_read);
        } else if at == rf_calibration {
            qemu.set_register(A0, 0)?;
            qemu.set_register(PC, registers[RA])?;
        } else if at == RESET_VECTOR {
            let problem = match qemu.word(RESET_REASON)? & 0x3F {
                WATCHDOG_RESET => "the watchdog reset the chip".to_string(),
                reason => format!("the chip was reset for reason {reason:#x}"),
            };
            let log = read_all(&mut qemu.resets)?;
            let registers = registers_before_reset(&String::from_utf8_lossy(&log));
            break (Some(problem), registers);
        } else {
            let at = symbols.describe(at);
            return Err(format!("stopped for an unknown reason ({stop}) at {at}"));
        }
    };
    if board.panicked() {
        let panic = describe_panic(&board.console, &symbols);
        return Err(format!("the firmware panicked: {panic}"));
    }
    if let Some(problem) = problem {
        let progress = board.progress();
        let calls = qemu.backtrace(&registers, &symbols);
        let read = last_read.map_or("none".into(), |(address, value)| {
            format!("{address:#x}, with the value {value:#x}")
        });
        return Err(format!(
            "{problem} ({progress}). Of the registers QEMU leaves out, it last read {read}. It was \
             at {calls}"
        ));
    }
    validate_saved_settings(&read_all(&mut qemu.flash)?[SETTINGS])?;
    Ok(format!("{}, settings saved", board.progress()))
}

/// Verify that the production boot saved a valid CRC-checked `boot_count == 1` record inside the
/// two A/B storage sectors, with no corrupt records or writes outside those sectors.
fn validate_saved_settings(partition: &[u8]) -> Result<(), String> {
    let sector_size = VirtualNorFlash::SECTOR_SIZE;
    if partition.len() < 2 * sector_size || !partition.len().is_multiple_of(sector_size) {
        return Err(format!(
            "unexpected bulb_cfg partition size: {} bytes",
            partition.len()
        ));
    }
    if partition[2 * sector_size..]
        .iter()
        .any(|&byte| byte != 0xFF)
    {
        return Err("the firmware wrote outside the two A/B storage sectors".into());
    }
    let mut flash = VirtualNorFlash::new(partition.len() / sector_size);
    flash.raw_bytes_mut().copy_from_slice(partition);
    let mut storage = StorageManager::new();
    let cfg = storage
        .load(&mut flash)
        .map_err(|err| format!("failed to scan saved settings: {err:?}"))?;
    let stats = storage.stats();
    if stats.corrupt_records_found > 0 {
        return Err(format!(
            "flash contains {} corrupt settings record(s)",
            stats.corrupt_records_found
        ));
    }
    let Some(cfg) = cfg else {
        return Err("the main loop ran but did not save a valid settings record to flash".into());
    };
    if cfg.boot_count != 1 {
        return Err(format!(
            "expected saved boot_count=1 after first boot, got {}",
            cfg.boot_count
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bulb_fw_core::{encode_frame_spi, SK6812_SPI_BUF_LEN};

    #[test]
    fn decodes_the_loads_and_stores_the_compiler_emits() {
        let mut registers = [0; 33];
        registers[11] = 0x6000_0100;
        let decode = |instruction| Access::decode(instruction, &registers);
        let access = |store, whole_register, address, instruction_bytes| {
            Some(Access {
                store,
                whole_register,
                register: 10,
                address,
                instruction_bytes,
            })
        };
        // lw a0, 8(a1); sw a0, -4(a1)
        assert_eq!(decode(0x0085_A503), access(false, true, 0x6000_0108, 4));
        assert_eq!(decode(0xFEA5_AE23), access(true, true, 0x6000_00FC, 4));
        // c.lw a0, 4(a1); c.sw a0, 64(a1). The upper half is the next instruction.
        assert_eq!(decode(0xFFFF_41C8), access(false, true, 0x6000_0104, 2));
        assert_eq!(decode(0xFFFF_C1A8), access(true, true, 0x6000_0140, 2));
        // lbu a0, -1(a1); sh a0, 2(a1); addi a0, a0, 1
        assert_eq!(decode(0xFFF5_C503), access(false, false, 0x6000_00FF, 4));
        assert_eq!(decode(0x00A5_9123), access(true, false, 0x6000_0102, 4));
        assert_eq!(decode(0x0015_0513), None);
    }

    const DIVIDE_BY_25: u32 = 24 << 12;
    const FRAME_DESCRIPTOR: u32 = 1 << 31 | 1 << 30 | (SK6812_SPI_BUF_LEN as u32) << 12;

    fn no_memory(_: u32, _: u32) -> Result<Vec<u8>, String> {
        Err("no memory needed".into())
    }

    /// A board with the LED supply on and the first DMA channel assigned to SPI2.
    fn ready_board() -> Board {
        let mut board = Board::new();
        for (address, value) in [
            (GPIO_ENABLE + 4, BOOST_PIN),
            (GPIO_OUT + 4, BOOST_PIN),
            (DMA_CHANNELS[0].1, DMA_SPI2),
            (SPI_DMA_CONF, SPI_DMA_TX_ENA),
            (SPI_USER, SPI_USR_MOSI),
        ] {
            board.write(address, value, &mut no_memory).unwrap();
        }
        board
    }

    /// Send one frame the way the driver does, with the DMA descriptor `control` word.
    fn send_frame(board: &mut Board, clock: u32, control: u32) -> Result<(), String> {
        let mut frame = [0; SK6812_SPI_BUF_LEN];
        encode_frame_spi(&[Rgbw::WARM_WHITE; LED_COUNT], &mut frame);
        let mut memory = |address: u32, len: u32| {
            let descriptor = [control, 0x3FC9_0000, 0].map(u32::to_le_bytes).concat();
            let source = if address == 0x3FC8_1234 {
                &descriptor[..]
            } else {
                &frame[..]
            };
            Ok(source[..len as usize].to_vec())
        };
        for (address, value) in [
            (DMA_CHANNELS[0].0, DMA_LINK_START | 0x8_1234),
            (SPI_CLOCK, clock),
            (SPI_DATA_BITS, SK6812_SPI_BUF_LEN as u32 * 8 - 1),
            (SPI_COMMAND, SPI_START),
        ] {
            board.write(address, value, &mut memory)?;
        }
        Ok(())
    }

    #[test]
    fn led_frames_are_read_through_the_dma_and_checked() {
        let mut board = ready_board();
        send_frame(&mut board, DIVIDE_BY_25, FRAME_DESCRIPTOR).unwrap();
        assert_eq!(board.lit_frames, 1);
        assert_eq!(board.read(GDMA) & DMA_TX_DONE, DMA_TX_DONE);
        assert_eq!(board.read(SPI_COMMAND), 0);
        // The firmware clears the flags before the next frame.
        board
            .write(GDMA + 0x0C, DMA_TX_DONE, &mut no_memory)
            .unwrap();
        assert_eq!(board.read(GDMA), 0);
        assert!(board.write(SPI_COMMAND, SPI_START, &mut no_memory).is_err());

        let divide_by_80 = 1 << 18 | 39 << 12;
        assert!(send_frame(&mut board, divide_by_80, FRAME_DESCRIPTOR).is_err());
        let not_owned = FRAME_DESCRIPTOR & !(1 << 31);
        assert!(send_frame(&mut board, DIVIDE_BY_25, not_owned).is_err());
        assert_eq!(board.lit_frames, 1);
        // Nothing assigned a DMA channel to SPI2 (with TX DMA, MOSI, and boost otherwise ready).
        let mut no_channel = Board::new();
        for (address, value) in [
            (GPIO_ENABLE + 4, BOOST_PIN),
            (GPIO_OUT + 4, BOOST_PIN),
            (SPI_DMA_CONF, SPI_DMA_TX_ENA),
            (SPI_USER, SPI_USR_MOSI),
        ] {
            no_channel.write(address, value, &mut no_memory).unwrap();
        }
        let err = send_frame(&mut no_channel, DIVIDE_BY_25, FRAME_DESCRIPTOR).unwrap_err();
        assert!(err.contains("without a DMA channel"), "{err}");

        // Missing TX DMA enable, missing MOSI enable, or LSB-first bit order must all fail.
        for (reg, bad_val, needle) in [
            (SPI_DMA_CONF, 0, "DMA_CONF[28]"),
            (SPI_USER, 0, "USER[27]"),
            (SPI_CTRL, SPI_WR_BIT_ORDER, "CTRL[26]"),
        ] {
            let mut bad = ready_board();
            bad.write(reg, bad_val, &mut no_memory).unwrap();
            let err = send_frame(&mut bad, DIVIDE_BY_25, FRAME_DESCRIPTOR).unwrap_err();
            assert!(err.contains(needle), "{err}");
        }
    }

    #[test]
    fn saved_settings_validation_rejects_corrupt_or_stray_writes() {
        use bulb_fw_core::PersistedConfig;

        let empty = vec![0xFF; SETTINGS.len()];
        assert!(validate_saved_settings(&empty).is_err());

        // Stray non-0xFF byte anywhere in the partition must not pass.
        let mut stray = empty.clone();
        stray[123] = 0x00;
        assert!(validate_saved_settings(&stray).is_err());

        // Valid CRC-checked record with boot_count = 1 passes.
        let mut flash = VirtualNorFlash::new(SETTINGS.len() / VirtualNorFlash::SECTOR_SIZE);
        let mut mgr = StorageManager::new();
        assert!(mgr.load(&mut flash).unwrap().is_none());
        let mut cfg = PersistedConfig {
            boot_count: 1,
            ..PersistedConfig::default()
        };
        mgr.save(&mut flash, &cfg).unwrap();
        assert!(validate_saved_settings(flash.raw_bytes()).is_ok());

        // Stray write outside sectors 0..2 fails.
        let mut outside = flash.raw_bytes().to_vec();
        outside[2 * VirtualNorFlash::SECTOR_SIZE] = 0x00;
        assert!(validate_saved_settings(&outside).is_err());

        // Wrong boot_count fails.
        let mut flash2 = VirtualNorFlash::new(SETTINGS.len() / VirtualNorFlash::SECTOR_SIZE);
        let mut mgr2 = StorageManager::new();
        assert!(mgr2.load(&mut flash2).unwrap().is_none());
        cfg.boot_count = 2;
        mgr2.save(&mut flash2, &cfg).unwrap();
        assert!(validate_saved_settings(flash2.raw_bytes()).is_err());
    }

    #[test]
    fn leds_need_their_supply_and_the_button_is_released() {
        let mut board = ready_board();
        assert_eq!(board.read(GPIO_IN), BOOST_PIN | BUTTON_PIN);
        board
            .write(GPIO_OUT + 8, BOOST_PIN, &mut no_memory)
            .unwrap();
        assert_eq!(board.read(GPIO_IN), BUTTON_PIN);
        send_frame(&mut board, DIVIDE_BY_25, FRAME_DESCRIPTOR).unwrap();
        assert_eq!(board.lit_frames, 0);
    }

    #[test]
    fn reads_the_last_register_dump_before_a_reset() {
        let log = "CPU Reset (CPU 0)\n pc       00000001\n x0/zero  00000000 x1/ra    00000002\n\
                   CPU Reset (CPU 0)\n V      =   0\n pc       420484a8\n mhartid  00000000\n\
                   x0/zero  00000000 x1/ra    420484b6 x2/sp    3fcccc30\n x8/s0    3fcccd20\n";
        let registers = registers_before_reset(log);
        assert_eq!(registers[PC], 0x4204_84A8);
        assert_eq!(registers[RA], 0x4204_84B6);
        assert_eq!(registers[FP], 0x3FCC_CD20);
    }

    #[test]
    fn panics_are_reported_with_function_names() {
        let symbols = Symbols::parse(
            "42010090 T _start\n42011000 t bulb::board::init\n42011008 t .Lhi\n3fc80000 b HEAP\n",
        );
        assert_eq!(symbols.address("_start"), Ok(0x4201_0090));
        assert!(symbols.address("HEAP").is_err());
        let console = "\u{1b}[31m\r\n\r\n==== PANIC ====\r\npanicked at src/main.rs:1:1:\r\noh no\
                       \r\n\u{1b}[0m\r\n\r\nBacktrace:\r\n\r\n0x42011010\r\n0x40001000\r\n\r\n";
        assert_eq!(
            describe_panic(console, &symbols),
            "panicked at src/main.rs:1:1: | oh no | Backtrace: | \
             0x42011010 bulb::board::init+0x10 | 0x40001000 in ROM"
        );
    }
}
