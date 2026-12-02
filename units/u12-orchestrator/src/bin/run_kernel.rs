//! Kernel run entry point for Path N AArch64 emulator.
//!
//! Boots an AArch64 Linux kernel image (default: /mnt/sdb1/aosp/Image) under
//! U12 Orchestrator and executes instructions until halt or max-steps limit.

use std::env;
use std::fs;
use std::path::Path;
use std::time::Instant;
use u11_snapshot;
use u12_orchestrator::virtio_blk::VirtioBlk;
use u12_orchestrator::{HaltReason, Orchestrator, StepOutcome, RAM_BASE};

const PID1_MARKER: &[u8] = b"[PATHN-TRACK-B] ARM64 STATIC /INIT LAUNCHED (PID 1)";
const M3_PID1_MARKER: &[u8] = b"M3-PID1 ";
const FUTEX_NULL_ELR: u64 = 0xffff_ff80_0825_91e4;
const FUTEX_NULL_ESR: u64 = 0x9600_0005;
const FUTEX_NULL_FAR: u64 = 0;
const FUTEX_FIXUP_RESUME: u64 = 0xffff_ff80_08c8_5a8c;

// T782 Build 16: SIGTERM flag — the handler only sets this atomic; the
// step loop checks it and breaks so a watchdog/timeout kill still
// flushes --save-snapshot (the save runs after the loop exits).
static SIGTERM_SEEN: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
extern "C" fn on_sigterm(_sig: libc::c_int) {
    SIGTERM_SEEN.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// T759: rewrite /chosen linux,initrd-start/end (u64 BE) in the in-RAM DTB
/// copy so the kernel unpacks the initramfs from the loader window.
/// Panics if /chosen or either property is absent, or a property is not u64.
fn patch_chosen_initrd(dtb: &mut [u8], start: u64, end: u64) {
    fn be32(b: &[u8], o: usize) -> u32 {
        u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
    }
    assert!(dtb.len() >= 40, "DTB too small for FDT header");
    assert_eq!(be32(dtb, 0), 0xd00dfeed, "bad FDT magic");
    let off_struct = be32(dtb, 8) as usize;
    let off_strings = be32(dtb, 12) as usize;
    let mut pos = off_struct;
    let mut path: Vec<String> = Vec::new();
    let mut patched = 0;
    while pos + 4 <= off_strings {
        match be32(dtb, pos) {
            1 => {
                let name_start = pos + 4;
                let name_end = dtb[name_start..off_strings]
                    .iter()
                    .position(|&c| c == 0)
                    .map(|i| name_start + i)
                    .expect("unterminated FDT node name");
                path.push(String::from_utf8_lossy(&dtb[name_start..name_end]).into_owned());
                pos = name_start + ((name_end - name_start + 4) / 4) * 4;
            }
            2 => {
                path.pop();
                pos += 4;
            }
            3 => {
                let len = be32(dtb, pos + 4) as usize;
                let nameoff = be32(dtb, pos + 8) as usize;
                let prop_start = off_strings + nameoff;
                let prop_end = dtb[prop_start..]
                    .iter()
                    .position(|&c| c == 0)
                    .map(|i| prop_start + i)
                    .expect("unterminated FDT property name");
                let prop = String::from_utf8_lossy(&dtb[prop_start..prop_end]).into_owned();
                let val_off = pos + 12;
                if path.len() == 2 && path[1] == "chosen"
                    && (prop == "linux,initrd-start" || prop == "linux,initrd-end")
                {
                    assert_eq!(len, 8, "initrd prop is not u64");
                    let v = if prop == "linux,initrd-start" { start } else { end };
                    dtb[val_off..val_off + 8].copy_from_slice(&v.to_be_bytes());
                    patched += 1;
                }
                pos = val_off + ((len + 3) / 4) * 4;
            }
            4 => pos += 4,
            9 => break,
            t => panic!("unknown FDT token"),
        }
    }
    assert_eq!(patched, 2, "patched less than 2 initrd props in /chosen");
    println!("[boot] Patched /chosen initrd range to {start:#x}..{end:#x}");
}

fn pid1_marker_seen(console_bytes: &[u8]) -> bool {
    [PID1_MARKER, M3_PID1_MARKER].iter().any(|marker| {
        console_bytes
            .windows(marker.len())
            .any(|window| window == *marker)
    })
}

// T773: detect the full snapshot format (snapshot_full blob) inside a
// snapshot file's payload (after the 8-byte step-count header). The full
// blob starts with a u64 U11-blob length followed by the U11 blob and the
// "PN12" marker; a legacy u11-only blob starts with SNAPSHOT_VERSION (8)
// as u32 + a u32 CPU count, which decodes as a multi-gibibyte length
// that can never point at a "PN12" inside the file — so this test is exact.
fn is_full_snapshot(blob: &[u8]) -> bool {
    if blob.len() < 12 {
        return false;
    }
    let u11_len = u64::from_le_bytes(blob[0..8].try_into().unwrap()) as usize;
    let marker_at = match 8usize.checked_add(u11_len) {
        Some(v) => v,
        None => return false,
    };
    blob.len() >= marker_at + 4 && blob[marker_at..marker_at + 4] == *b"PN12"
}

fn futex_vector_matches(esr: u64, far: u64, elr: u64) -> bool {
    esr == FUTEX_NULL_ESR && far == FUTEX_NULL_FAR && elr == FUTEX_NULL_ELR
}

// U12 stores NZCV in CpuState::pstate and DAIF in CpuState::sysregs.daif.
// The live kernel runner stays at EL1h, so combine those fields for a
// QEMU-comparable architectural PSTATE in diagnostic captures.
fn architectural_pstate(nzcv: u64, daif: u64) -> u64 {
    (nzcv & 0xF000_0000) | (daif & 0x3C0) | 0x5
}

fn print_help() {
    println!("Usage: run_kernel [OPTIONS]");
    println!();
    println!("Options:");
    println!("  --kernel <PATH>       Path to ARM64 kernel Image (default: /mnt/sdb1/aosp/Image)");
    println!("  --dtb <PATH>          Path to device tree blob (optional; x0 set to DTB address if given)");
    println!("  --dtb-as-is         Load the --dtb blob as-is; skip the T570 substitution of a <2000-byte DTB with the QEMU runtime DTB");
    println!("  --initrd <PATH>       Path to initramfs CPIO (optional; loaded at 0x4800_0000 per Track B layout)");
    println!("  --blk <SLOT:PATH[:ro]>  Attach a virtio-blk device (slot 8..=10, repeatable; e.g. --blk 8:/path/system.img:ro)");
    println!("  --max-steps <N>       Step budget cap (default: 2000000)");
    println!("  --trace <FILE>        Enable per-step execution tracing to file");
    println!("  --break-pc <HEX>      Capture registers before and after one instruction at PC");
    println!("  --break-hit <N>       With --break-pc, capture the Nth visit (default: 1)");
    println!("  --enable-guest-quirks Enable legacy memblock/vmemmap guest-state interventions");
    println!("  --survey              Enable survey mode (discovery only, never progress)");
    println!("  --save-snapshot <PATH>  Write emulator snapshot to PATH after the run");
    println!("                        (T782 B17a: on IllegalInstruction also writes PATH.fault.<step>)");
    println!("  --save-at <STEP>     With --save-snapshot: save when step counter reaches STEP and exit");
    println!("                        (default: save at end of run)");
    println!("  --save-every <N>     With --save-snapshot: auto-save every N steps to PATH.<step>");
    println!("                        (e.g. --save-snapshot snap.bin --save-every 100000)");
    println!("                        Enables restart from pre-divergence snapshot instead of reset.");
    println!("  --load-snapshot <PATH>  Restore emulator state from PATH instead of fresh boot;");
    println!("                        --max-steps then counts from the snapshot's step count.");
    println!("                        Snapshot files store an 8-byte LE step count header.");
    println!("                        Full-format (T773) files carry the GIC distributor state;");
    println!("                        legacy u11-only files still load (IRQs will not flow).");
    println!("  --no-marker-break     Do not stop the run when the PID-1 marker is seen;");
    println!("  --skip-ram-search     Skip the 4x1GiB post-run RAM scans (T776: step-timing proof);");
    println!("                        for verifying a resume from a marker snapshot.");
    println!("  --help, -h            Print this help text");
}

/// T776: step-only rate from the step-timing window (steps executed inside
/// the window / window seconds). A zero window yields 0.0, never inf/NaN.
fn step_rate(steps: u64, secs: f64) -> f64 {
    if secs > 0.0 {
        steps as f64 / secs
    } else {
        0.0
    }
}

/// T782 Step 4 b8 syscalls probe: read a guest NUL-terminated ASCII string
/// at VA `ptr` via the fetch path. Best effort only: XN data pages fail
/// translation, so this returns None for stack/.rodata strings.
fn guest_cstr(orch: &Orchestrator, ptr: u64) -> Option<String> {
    let mut s = String::new();
    for (_, w) in orch.debug_fetch_around(ptr, 8) {
        let word = w.ok()?;
        for b in word.to_le_bytes() {
            if b == 0 {
                return if s.is_empty() { None } else { Some(s) };
            }
            if !(0x20..0x7f).contains(&b) {
                return None;
            }
            s.push(b as char);
        }
    }
    None
}

fn main() {
    let mut kernel_path = "/mnt/sdb1/aosp/Image".to_string();
    let mut dtb_path: Option<String> = None;
    let mut initrd_path: Option<String> = None;
    let mut max_steps: u64 = 2_000_000;
    let mut trace_file: Option<String> = None;
    let mut break_pc: Option<u64> = None;
    let mut break_hit: u64 = 1;
    let mut break_hits_seen: u64 = 0;
    let mut guest_quirks_enabled = false;
    let mut dtb_as_is = false;
    let mut dump_around: Option<usize> = None;
    let mut dump_console = false;
    let mut console_output: Option<String> = None;
    let mut survey = false;
    let mut no_marker_break = false;
    let mut skip_ram_search = false;
    let mut save_snapshot: Option<String> = None;
    let mut save_at: Option<u64> = None;
    let mut save_every: Option<u64> = None;
    let mut load_snapshot: Option<String> = None;
    let mut blk_specs: Vec<String> = Vec::new();

    let args: Vec<String> = env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--help" | "-h" => {
                print_help();
                return;
            }
            "--kernel" => {
                i += 1;
                if i < args.len() {
                    kernel_path = args[i].clone();
                }
            }
            "--dtb" => {
                i += 1;
                if i < args.len() {
                    dtb_path = Some(args[i].clone());
                }
            }
            "--initrd" => {
                i += 1;
                if i < args.len() {
                    initrd_path = Some(args[i].clone());
                }
            }
            "--blk" => {
                i += 1;
                if i < args.len() {
                    blk_specs.push(args[i].clone());
                }
            }
            "--max-steps" => {
                i += 1;
                if i < args.len() {
                    if let Ok(val) = args[i].parse() {
                        max_steps = val;
                    }
                }
            }
            "--trace" => {
                i += 1;
                if i < args.len() {
                    trace_file = Some(args[i].clone());
                }
            }
            "--break-pc" => {
                i += 1;
                if i < args.len() {
                    let raw = args[i].strip_prefix("0x").unwrap_or(&args[i]);
                    match u64::from_str_radix(raw, 16) {
                        Ok(value) => break_pc = Some(value),
                        Err(_) => {
                            eprintln!("Invalid --break-pc address: {}", args[i]);
                            std::process::exit(2);
                        }
                    }
                }
            }
            "--break-hit" => {
                i += 1;
                if i < args.len() {
                    break_hit = args[i].parse().unwrap_or_else(|_| {
                        eprintln!("Invalid --break-hit count: {}", args[i]);
                        std::process::exit(2);
                    });
                    if break_hit == 0 {
                        eprintln!("--break-hit must be at least 1");
                        std::process::exit(2);
                    }
                }
            }
            "--enable-guest-quirks" => {
                guest_quirks_enabled = true;
            }
            "--dtb-as-is" => {
                dtb_as_is = true;
            }
            "--dump-around" => {
                i += 1;
                if i < args.len() {
                    dump_around = Some(args[i].parse().unwrap_or(8));
                }
            }
            "--dump-console" => {
                dump_console = true;
            }
            "--console-output" => {
                i += 1;
                if i < args.len() {
                    console_output = Some(args[i].clone());
                }
            }
            "--survey" => {
                // HARD RULE: Survey mode is discovery only — it must NEVER be used
                // to claim boot progress or move any baseline.
                survey = true;
            }
            // T773: do not break the run when the PID-1 marker is seen.
            // Needed to verify a resume from a snapshot taken AT the marker:
            // the restored console already contains the marker (full format)
            // or the guest re-prints it (legacy), so the default break would
            // stop the verification run after ~1 step / ~39k steps.
            "--no-marker-break" => {
                no_marker_break = true;
            }
            // T776: skip the 4x1GiB post-run RAM scans entirely.
            "--skip-ram-search" => {
                skip_ram_search = true;
            }
            "--save-snapshot" => {
                i += 1;
                if i < args.len() {
                    save_snapshot = Some(args[i].clone());
                }
            }
            "--save-at" => {
                i += 1;
                if i < args.len() {
                    if let Ok(val) = args[i].parse() {
                        save_at = Some(val);
                    }
                }
            }
            "--save-every" => {
                i += 1;
                if i < args.len() {
                    if let Ok(val) = args[i].parse() {
                        save_every = Some(val);
                    }
                }
            }
            "--load-snapshot" => {
                i += 1;
                if i < args.len() {
                    load_snapshot = Some(args[i].clone());
                }
            }
            other => {
                eprintln!("Unknown argument: {other}");
                print_help();
                std::process::exit(1);
            }
        }
        i += 1;
    }

    // T776: wall clock starts here (before snapshot/kernel load) so the
    // [step-timing] line can separate load time from stepping time.
    let wall_start = Instant::now();
    let mut orch = Orchestrator::new();
    orch.set_guest_quirks_enabled(guest_quirks_enabled);
    // T781: attach virtio-blk devices BEFORE any snapshot load, so
    // restore_full_in_place can merge saved device state into them.
    for spec in &blk_specs {
        // SPEC: <slot>:<path>[:ro] — slot 8..=10 (see virtio_blk).
        let mut parts = spec.splitn(3, ':');
        let slot: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or_else(|| {
            eprintln!("Invalid --blk slot in spec: {spec}");
            std::process::exit(2);
        });
        let path = parts.next().unwrap_or_else(|| {
            eprintln!("Invalid --blk path in spec: {spec}");
            std::process::exit(2);
        });
        let ro = parts.next().map(|s| s == "ro").unwrap_or(false);
        match VirtioBlk::open_file(slot, path, ro) {
            Ok(dev) => {
                println!(
                    "[blk] slot {slot} base {:#x} irq {} path {path} ro={ro} capacity {} sectors",
                    dev.base, dev.irq_id, dev.capacity_sectors
                );
                orch.blks.push(dev);
            }
            Err(e) => {
                eprintln!("Failed to attach --blk {spec}: {e}");
                std::process::exit(2);
            }
        }
    }
    println!("[guest-quirks] enabled={}", orch.guest_quirks_enabled());
    if let Some(ref tf) = trace_file {
        orch.enable_trace_file(tf)
            .expect("failed to open trace output file");
        println!("[trace] Writing per-step execution trace to {tf}");
    }
    if survey {
        // HARD RULE: Survey mode is discovery only — it must NEVER be used
        // to claim boot progress or move any baseline.
        orch.set_survey_mode(true);
        println!("[survey] Survey mode active: skipping unimplemented opcodes (discovery only)");
    }

    // Snapshot load takes precedence over fresh boot: the restored
    // MachineState already contains kernel, DTB, registers, RAM, etc.
    // File format: u64 LE step-count header followed by the snapshot blob —
    // either the T773 full format (snapshot_full, carries the GIC
    // distributor state) or the legacy u11-only format (distributor state
    // was never saved; it defaults to cold-boot state and IRQs will not
    // flow from a legacy snapshot).
    if let Some(ref snap_path) = load_snapshot {
        let bytes = fs::read(snap_path).expect("failed to read snapshot file");
        if bytes.len() < 8 {
            eprintln!("Error: snapshot file too short (missing step-count header)");
            std::process::exit(1);
        }
        let saved_steps = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
        if is_full_snapshot(&bytes[8..]) {
            orch.restore_full_in_place(&bytes[8..])
                .expect("failed to restore full snapshot");
            orch.clear_halt(); // T782 Build 6: a post-halt snapshot carries a stale latched halt; clear it so the resume steps instead of replaying the halt.
            // The header step count is authoritative (it equals the blob's).
            orch.steps = saved_steps;
            let pc = orch.machine.cpu[0].pc;
            println!(
                "[snapshot] Loaded FULL {} bytes from {snap_path} at step {saved_steps}, PC={pc:#018x}",
                bytes.len()
            );
        } else {
            let state = u11_snapshot::restore(&bytes[8..]).expect("failed to restore snapshot");
            let pc = state.cpu[0].pc;
            *orch.machine_mut() = state;
            orch.steps = saved_steps;
            println!(
                "[snapshot] Loaded LEGACY {} bytes from {snap_path} at step {saved_steps}, PC={pc:#018x}",
                bytes.len()
            );
        }
        println!(
            "[boot] Resuming from snapshot. Running up to {max_steps} steps from step {}...",
            orch.steps()
        );
    } else {
        let path = Path::new(&kernel_path);
        if !path.exists() {
            eprintln!("Error: kernel image not found at {kernel_path}");
            std::process::exit(1);
        }

        let kernel_bytes = fs::read(path).expect("failed to read kernel image");

        // ARM64 Linux boot protocol (matches QEMU -machine virt):
        // - Kernel Image loaded at RAM_BASE + TEXT_OFFSET (0x80000)
        // - PC set to kernel entry (RAM_BASE + 0x80000)
        // - X0 = DTB physical address (if --dtb given)
        // - SP left as 0 (kernel sets up its own stack)
        const TEXT_OFFSET: u64 = 0x80000;
        const KERNEL_LOAD_ADDR: u64 = RAM_BASE + TEXT_OFFSET;
        let ram = &mut orch.machine_mut().ram;
        let load_len = kernel_bytes.len().min(ram.len() - TEXT_OFFSET as usize);
        let k_off = TEXT_OFFSET as usize;
        ram[k_off..k_off + load_len].copy_from_slice(&kernel_bytes[..load_len]);

        // Linux kernel entry point
        orch.machine_mut().cpu[0].pc = KERNEL_LOAD_ADDR;
        orch.machine_mut().cpu[0].sp = 0;
        orch.machine_mut().cpu[0].regs = [0; 31];
        // QEMU hands off to the kernel at EL1h with DAIF=0x3c0. DAIF is
        // stored in SysRegs; CpuState::pstate carries the live NZCV flags.
        orch.machine_mut().cpu[0].regs[4] = KERNEL_LOAD_ADDR;
        orch.machine_mut().cpu[0].pstate = 0x4000_0005; // boot Z flag, EL1h mode

        // Initrd (Shelf Job 2, 2026-10-05): Track B QEMU layout.
        // - Initramfs CPIO at 0x4800_0000 (INITRD_LOAD_ADDR)
        // - DTB at 0x4B40_0000 (DTB_LOAD_ADDR, T759: moved from 0x4820_0000 so the
        //   initrd window is 0x4800_0000..0x4B40_0000 = 54,525,952 B, fitting the
        //   53,753,325 B contract CPIO with 772,627 B margin)
        // - Kernel Image at 0x4008_0000 (unchanged)
        // Non-overlapping: kernel ends at 0x4168_1200, initrd ends 0x4B34_35ED,
        // DTB is 2049 bytes at 0x4B40_0000, guest SP moved to 0x4C00_0000 (was
        // 0x4830_0000, inside the widened window). All clear of each other and
        // framebuffer (0x7F00_0000).
        const INITRD_LOAD_ADDR: u64 = RAM_BASE + 0x0800_0000; // 0x4800_0000
        const DTB_LOAD_ADDR: u64 = RAM_BASE + 0x0B40_0000; // 0x4B40_0000 (T759: widened initrd window 0x4800_0000..0x4B40_0000 = 54,525,952 B for the 53,753,325 B contract CPIO)
        let mut initrd_range: Option<(u64, u64)> = None;
        if let Some(ref initrd_p) = initrd_path {
            let initrd_bytes = fs::read(initrd_p).expect("failed to read initrd");
            let off = (INITRD_LOAD_ADDR - RAM_BASE) as usize;
            let ram = &mut orch.machine_mut().ram;
            assert!(
                off + initrd_bytes.len() <= ram.len(),
                "initrd does not fit in RAM"
            );
            // Verify no overlap with DTB region (DTB loads after initrd)
            assert!(
                INITRD_LOAD_ADDR + initrd_bytes.len() as u64 <= DTB_LOAD_ADDR,
                "initrd overlaps DTB region"
            );
            ram[off..off + initrd_bytes.len()].copy_from_slice(&initrd_bytes);
            initrd_range = Some((
                INITRD_LOAD_ADDR,
                INITRD_LOAD_ADDR + initrd_bytes.len() as u64,
            ));
            println!(
                "[boot] Loaded initrd ({} bytes) at {INITRD_LOAD_ADDR:#x}",
                initrd_bytes.len()
            );
        }
        if let Some(ref dtb_p) = dtb_path {
            let raw_dtb_bytes = fs::read(dtb_p).expect("failed to read DTB");
            // QEMU bootloader alignment (T570):
            // When QEMU boots with `-dtb minimal-virt-fixed.dtb`, QEMU's `arm_load_dtb()`
            // expands the DTB from 1,465 bytes to 22,930 bytes, enriching it with
            // `/chosen` (bootargs, initrd range), `/memory@40000000`, and `/psci` nodes.
            // If the raw un-enriched minimal DTB is provided, align it to QEMU's
            // Cortex-A53 virt runtime DTB so guest RAM at DTB_LOAD_ADDR matches QEMU.
            const QEMU_VIRT_RUNTIME_DTB: &[u8] = include_bytes!("../../../../guest-image/qemu-virt-runtime.dtb");
            // T783: the in-tree DTB (1,481 B Build 21; 1,842 B with the
            // virtio-blk nodes) is a complete DTB, but the T570 size
            // heuristic (< 2000 bytes) cannot tell it from the old
            // 1,465-byte minimal DTB and would silently substitute the
            // QEMU runtime DTB — which has NO virtio-mmio nodes, so the
            // guest never probes the --blk devices. --dtb-as-is loads the
            // given DTB verbatim; the default (substitute) is unchanged.
            let dtb_bytes: &[u8] = if raw_dtb_bytes.len() < 2000 && !dtb_as_is {
                println!(
                    "[boot] Aligning minimal DTB ({} bytes) to QEMU Cortex-A53 virt runtime DTB ({} bytes)",
                    raw_dtb_bytes.len(),
                    QEMU_VIRT_RUNTIME_DTB.len()
                );
                QEMU_VIRT_RUNTIME_DTB
            } else {
                if dtb_as_is && raw_dtb_bytes.len() < 2000 {
                    println!(
                        "[boot] DTB as-is (--dtb-as-is): loading {} bytes without QEMU alignment",
                        raw_dtb_bytes.len()
                    );
                }
                &raw_dtb_bytes
            };
            let off = (DTB_LOAD_ADDR - RAM_BASE) as usize;
            let ram = &mut orch.machine_mut().ram;
            assert!(off + dtb_bytes.len() <= ram.len(), "DTB does not fit in RAM");
            ram[off..off + dtb_bytes.len()].copy_from_slice(dtb_bytes);
            // T759: the contract DTB bakes in initrd [0x110000000, 0x1133435ed),
            // outside the 1 GiB guest RAM. Rewrite /chosen in the RAM copy so the
            // kernel looks at the loader window instead. (QEMU rewrites this
            // range at load; run_kernel never did - see the DTB open item.)
            if let Some((start, end)) = initrd_range {
                patch_chosen_initrd(&mut ram[off..off + dtb_bytes.len()], start, end);
            }
            orch.machine_mut().cpu[0].regs[0] = DTB_LOAD_ADDR;
            println!(
                "[boot] Loaded DTB ({} bytes) at {DTB_LOAD_ADDR:#x}, x0 set",
                dtb_bytes.len()
            );
        }

        println!(
            "[boot] Loaded {} bytes at {KERNEL_LOAD_ADDR:#x}. Running up to {max_steps} steps...",
            load_len
        );
    }

    let mut halt_reason = None;
    let mut saved_at_step: Option<u64> = None;
    let mut break_captured = false;
    let mut oracle_hits: u64 = 0;
    let trace_start: Option<u64> = env::var("TRACE_WINDOW_START").ok().and_then(|s| s.parse().ok());
    let trace_end: Option<u64> = env::var("TRACE_WINDOW_END").ok().and_then(|s| s.parse().ok());
    let periodic_sample: bool = env::var_os("TRACE_PERIODIC_1M").is_some();
    // T782 Step 4 b8 syscalls probe: EL0 SVC/ERET tracer, env-gated
    // (TRACE_EL0_SYSCALLS=1). Permanent flag. SVC entry is detected by
    // an svc_count() delta across one step_vcpu(); ERET return by an
    // EL1->EL0 mode transition across one step. Pending syscalls are
    // keyed by (TPIDR_EL0, callsite): TPIDR alone is NOT enough, two
    // threads can share one TPIDR (clone without CLONE_SETTLS) with
    // overlapping in-flight syscalls, and one entry per TPIDR lets
    // the later SVC overwrite the earlier one, so the earlier call's
    // ERET is logged as the later call's return (cold boot: the read
    // SVC at 330,336,033 was overwritten by the execve SVC at
    // 330,414,758, and the read's 98-byte ERET at 331,833,779 was
    // logged as the execve's return). The ERET's ELR-4 recovers the
    // callsite, so the return lookup uses the same (TPIDR, callsite) key.
    let trace_syscalls: bool = env::var_os("TRACE_EL0_SYSCALLS").is_some();
    let mut pending_svc: std::collections::HashMap<(u64, u64), (u64, u64)> =
        std::collections::HashMap::new(); // (tpidr, callsite) -> (x8, svc_step)
    // Track last 10,000 PCs in a ring buffer for Cap Rule verification
    let mut last_10k_pcs = vec![0u64; 10_000];
    let mut last_10k_idx = 0;
    let mut last_10k_count = 0;
    let mut last_marker_check_len = 0;
    let mut reported_data_abort_count = 0;
    // T782 Build 16: [data-abort] print gating (see the print site).
    let data_abort_verbose = env::var_os("T782_DATA_ABORT_LOG").is_some();
    let mut last_data_abort_pair = (0u64, 0u64);
    let mut data_abort_pair_repeats = 0u64;
    let mut futex_exact_occurrences = 0u64;
    let mut futex_resume_count = 0u64;
    let mut futex_mismatch_count = 0u64;
    let mut pending_futex_steps = Vec::new();
    let mut el0_steps = 0u64;
    let mut el1_steps = 0u64;
    let mut first_el0_step: Option<u64> = None;
    let mut last_el0_pc: Option<u64> = None;
    // T776: step-timing window starts AFTER snapshot/kernel load completes
    // and ends when the stepping loop exits, BEFORE any ram-search runs.
    let step_base = orch.steps();
    let step_start = Instant::now();
    // Lane C hotloop (T782 Step 1c build #3): countdown to the next
    // progress line instead of one u64 modulo per step (~10% of step
    // cost). Fires at exactly the same absolute step counts as the
    // old `s % 2_000_000 == 0` test (2M, 4M, 6M, ...), including
    // across a snapshot resume (step_base is the resume count). The
    // --save-every modulo below is untouched (only active when that
    // flag is passed).
    let mut next_progress: u64 = (step_base / 2_000_000 + 1) * 2_000_000;
    // T782 Build 16: SIGTERM (watchdog/timeout kill) breaks the loop so
    // --save-snapshot flushes instead of dying mid-run with no snapshot.
    unsafe { libc::signal(libc::SIGTERM, on_sigterm as *const () as libc::sighandler_t); }
    for _ in 0..max_steps {
        if SIGTERM_SEEN.load(std::sync::atomic::Ordering::SeqCst) {
            println!("[sigterm] SIGTERM seen at step {}, flushing snapshot", orch.steps());
            break;
        }
        let step = orch.steps();
        let is_el0 = (orch.machine().cpu[0].pstate & 0x1f) == 0;
        if is_el0 {
            el0_steps += 1;
            if first_el0_step.is_none() {
                first_el0_step = Some(step);
                println!("[el0] FIRST EL0 EXECUTION at step {step}, PC={:#018x}", orch.machine().cpu[0].pc);
            }
            last_el0_pc = Some(orch.machine().cpu[0].pc);
        } else {
            el1_steps += 1;
        }
        if orch.machine().cpu[0].pc == FUTEX_FIXUP_RESUME {
            if !pending_futex_steps.is_empty() {
                let event_step = pending_futex_steps.remove(0);
                futex_resume_count += 1;
                println!(
                    "[futex-fixup] event_step={event_step} fixup_resume={FUTEX_FIXUP_RESUME:#018x} resume_step={step}"
                );
            }
        }
        if let Some(target) = break_pc {
            let cpu = &orch.machine().cpu[0];
            if cpu.pc == target {
                break_hits_seen += 1;
                if break_hits_seen < break_hit {
                    let _ = orch.step_vcpu();
                    continue;
                }
                let fetched = orch
                    .debug_fetch_around(target, 1)
                    .first()
                    .and_then(|(_, word)| word.as_ref().ok().copied());
                if let Some(word) = fetched {
                    println!("[break] before pc={target:#018x} word={word:#010x}");
                } else {
                    println!("[break] before pc={target:#018x} word=<fetch unavailable>");
                }
                let pstate = architectural_pstate(cpu.pstate, cpu.sysregs.daif);
                println!(
                    "[break] before x1={:#018x} x2={:#018x} x8={:#018x} x24={:#018x} pstate={:#010x}",
                    cpu.regs[1], cpu.regs[2], cpu.regs[8], cpu.regs[24], pstate
                );
                println!(
                    "[break] before pstate parts nzcv={:#010x} daif={:#05x} mode=EL1h",
                    cpu.pstate & 0xF000_0000,
                    cpu.sysregs.daif & 0x3C0
                );
                match orch.step_vcpu() {
                    StepOutcome::Halted(reason) => halt_reason = Some(reason),
                    StepOutcome::WfiYield { addr } => halt_reason = Some(HaltReason::Wfi { addr }),
                    StepOutcome::Continue => {}
                }
                let cpu = &orch.machine().cpu[0];
                let pstate = architectural_pstate(cpu.pstate, cpu.sysregs.daif);
                println!(
                    "[break] after pc={:#018x} x1={:#018x} x2={:#018x} x8={:#018x} x24={:#018x} pstate={:#010x}",
                    cpu.pc, cpu.regs[1], cpu.regs[2], cpu.regs[8], cpu.regs[24], pstate
                );
                println!(
                    "[break] after pstate parts nzcv={:#010x} daif={:#05x} mode=EL1h",
                    cpu.pstate & 0xF000_0000,
                    cpu.sysregs.daif & 0x3C0
                );
                break_captured = true;
                break;
            }
        }
        let cur_pc = orch.machine().cpu[0].pc;
        last_10k_pcs[last_10k_idx] = cur_pc;
        last_10k_idx = (last_10k_idx + 1) % 10_000;
        if last_10k_count < 10_000 {
            last_10k_count += 1;
        }
        let sample_step = orch.steps() + 1;
        let should_sample = match (trace_start, trace_end) {
            (Some(st), Some(en)) => sample_step >= st && sample_step <= en,
            (Some(st), None) => sample_step >= st,
            (None, Some(en)) => sample_step <= en,
            (None, None) => false,
        } || (periodic_sample && ((7_450..=7_600).contains(&sample_step)
            || (sample_step >= 9_994 && (sample_step - 9_994) % 10_000 == 0)
            || (999_990..=1_000_006).contains(&sample_step)));

        if should_sample {
            let sample_word = orch
                .debug_fetch_around(cur_pc, 1)
                .first()
                .and_then(|(_, word)| word.as_ref().ok().copied())
                .unwrap_or(0);
            let cpu = &orch.machine().cpu[0];
            let mut sample = format!(
                "[sample] step={sample_step} insn_pc={cur_pc:#018x} word={sample_word:#010x}"
            );
            for (index, reg) in cpu.regs.iter().enumerate() {
                use std::fmt::Write as FmtWrite;
                write!(&mut sample, " x{index}={reg:#018x}").unwrap();
            }
            use std::fmt::Write as FmtWrite;
            write!(
                &mut sample,
                " sp={:#018x} pc={:#018x} cpsr={:#010x} SCTLR_EL1={:#010x} VBAR_EL1={:#018x} TTBR0_EL1={:#018x} TCR_EL1={:#018x} TTBR1_EL1={:#018x} MAIR_EL1={:#018x} UART_BYTES={}",
                cpu.sp,
                cpu.pc,
                architectural_pstate(cpu.pstate, cpu.sysregs.daif),
                cpu.sysregs.sctlr_el1,
                cpu.sysregs.vbar_el1,
                cpu.sysregs.ttbr0_el1,
                cpu.sysregs.tcr_el1,
                cpu.sysregs.ttbr1_el1,
                cpu.sysregs.mair_el1,
                orch.console().tx_bytes.len(),
            )
            .unwrap();
            println!("{sample}");
        }
        if cur_pc == 0xffffff8008089560 {
            oracle_hits += 1;
            let cpu = &orch.machine().cpu[0];
            let ttbr0 = cpu.sysregs.ttbr0_el1;
            let ttbr1 = cpu.sysregs.ttbr1_el1;
            let x3 = cpu.regs[3];
            let x4 = cpu.regs[4];
            let x5 = cpu.regs[5];
            let lr = cpu.regs[30];
            let s = orch.steps();
            println!(
                "[ORACLE_RUST] hit #{oracle_hits} step={s} pc={cur_pc:#018x} TTBR1={ttbr1:#018x} TTBR0={ttbr0:#018x} x3={x3:#018x} x4={x4:#018x} x5={x5:#018x} LR={lr:#018x}"
            );
            use std::io::Write;
            std::io::stdout().flush().ok();
        }
        // T782 Step 4 b8 syscalls probe: pre-step EL0 regs (the SVC call).
        let pre_mode = orch.machine().cpu[0].pstate & 0x1f;
        let pre_svc = orch.svc_count();
        let (pre_x0, pre_x1, pre_x2, pre_x3, pre_x8, pre_lr, pre_tpidr) =
            if trace_syscalls && is_el0 {
                let cpu = &orch.machine().cpu[0];
                (
                    cpu.regs[0], cpu.regs[1], cpu.regs[2], cpu.regs[3], cpu.regs[8],
                    cpu.regs[30], cpu.sysregs.tpidr_el0,
                )
            } else {
                (0, 0, 0, 0, 0, 0, 0)
            };
        let outcome = orch.step_vcpu();
        if trace_syscalls {
            // v2: log EVERY SVC (execveat 281 was invisible to the v1 six-number filter).
            if orch.svc_count() > pre_svc && is_el0 {
                let elr = orch.machine().cpu[0].sysregs.elr_el1;
                let callsite = elr.wrapping_sub(4);
                pending_svc.insert((pre_tpidr, callsite), (pre_x8, step));
                let mut line = format!(
                    "[syscall] step={step} tpidr={pre_tpidr:#018x} elr={elr:#018x} callsite={:#018x} x8={pre_x8} x0={pre_x0:#018x} x1={pre_x1:#018x} x2={pre_x2:#018x} x3={pre_x3:#018x} lr={pre_lr:#018x}",
                    elr.wrapping_sub(4)
                );
                if pre_x8 == 56 {
                    if let Some(path) = guest_cstr(&orch, pre_x1) {
                        line.push_str(&format!(" path={path:?}"));
                    }
                }
                println!("{line}");
                use std::io::Write;
                std::io::stdout().flush().ok();
            }
            let post_mode = orch.machine().cpu[0].pstate & 0x1f;
            if matches!(pre_mode, 4 | 5) && post_mode == 0 {
                let cpu = &orch.machine().cpu[0];
                let ret = cpu.regs[0] as i64;
                let tpidr = cpu.sysregs.tpidr_el0;
                let callsite = cpu.sysregs.elr_el1.wrapping_sub(4);
                match pending_svc.remove(&(tpidr, callsite)) {
                    Some((x8, svc_step)) => {
                        println!(
                            "[syscall-ret] step={} svc_step={svc_step} x8={x8} ret={ret} errno={} callsite={callsite:#018x} tpidr={tpidr:#018x} elr={:#018x}",
                            orch.steps(),
                            if ret < 0 { -ret } else { 0 },
                            cpu.sysregs.elr_el1
                        );
                        use std::io::Write;
                        std::io::stdout().flush().ok();
                    }
                    None => {
                        // Orphan ERET: a syscall whose SVC predates the snapshot.
                        // Genuine only if the return address follows an SVC insn
                        // (IRQ returns to EL0 fail this test and stay silent).
                        let elr = cpu.sysregs.elr_el1;
                        let is_svc_ret = orch
                            .debug_fetch_around(elr.wrapping_sub(4), 1)
                            .first()
                            .and_then(|(_, w)| w.as_ref().ok().copied())
                            .map(|word| (word & 0xFFE0_001F) == 0xD400_0001)
                            .unwrap_or(false);
                        if is_svc_ret {
                            println!(
                                "[syscall-ret-orphan] step={} ret={ret} errno={} tpidr={tpidr:#018x} elr={elr:#018x} callsite={:#018x}",
                                orch.steps(),
                                if ret < 0 { -ret } else { 0 },
                                elr.wrapping_sub(4)
                            );
                            use std::io::Write;
                            std::io::stdout().flush().ok();
                        }
                    }
                }
            }
        }
        match outcome {
            StepOutcome::Continue => {}
            StepOutcome::WfiYield { addr } => {
                halt_reason = Some(HaltReason::Wfi { addr });
                break;
            }
            StepOutcome::Halted(reason) => {
                // T782 B17a: fault snapshot — on IllegalInstruction,
                // dump the pre-fault architectural state immediately
                // so the next build resumes at this step instead of
                // replaying billions of proven steps. At halt the PC
                // still points at the faulting instruction (never
                // advanced), the step counter is uncounted for the
                // faulting instruction, and the halt flag is latched
                // but cleared by the load path — so the snapshot IS
                // pre-fault state and resumes AT the faulting word.
                // Same format as --save-every (u64 LE step header +
                // snapshot_full blob); path is {base}.fault.{steps}.
                // Launch note: prune {base}.fault.* to the latest 2
                // alongside rolling.snap.* (retention cap).
                if let (Some(ref base), HaltReason::IllegalInstruction { .. }) =
                    (&save_snapshot, &reason)
                {
                    let path = format!("{}.fault.{}", base, orch.steps());
                    let blob = orch.snapshot_full();
                    let mut out = Vec::with_capacity(8 + blob.len());
                    out.extend_from_slice(&orch.steps().to_le_bytes());
                    out.extend_from_slice(&blob);
                    if fs::write(&path, &out).is_ok() {
                        println!(
                            "[fault-snapshot] Saved {} bytes to {} at step {} (IllegalInstruction)",
                            out.len(),
                            path,
                            orch.steps()
                        );
                    }
                }
                halt_reason = Some(reason);
                break;
            }
        }
        let s = orch.steps();
        let data_abort_count = orch.data_abort_count();
        if data_abort_count > reported_data_abort_count {
            let cpu = &orch.machine().cpu[0];
            let esr = cpu.sysregs.esr_el1;
            let far = cpu.sysregs.far_el1;
            let elr = cpu.sysregs.elr_el1;
            if elr == FUTEX_NULL_ELR {
                if futex_vector_matches(esr, far, elr) {
                    futex_exact_occurrences += 1;
                    pending_futex_steps.push(s);
                } else {
                    futex_mismatch_count += 1;
                }
            }
            // T782 Build 16: per-fault [data-abort] lines are log-spam
            // at boot scale; print every fault only with
            // T782_DATA_ABORT_LOG set, else a summary every 1,000
            // faults and once when the same (FAR, ELR) repeats past
            // 10 consecutive faults.
            let same_pair = (far, elr) == last_data_abort_pair;
            data_abort_pair_repeats = if same_pair {
                data_abort_pair_repeats + 1
            } else {
                1
            };
            last_data_abort_pair = (far, elr);
            if data_abort_verbose
                || data_abort_count % 1000 == 0
                || data_abort_pair_repeats == 11
            {
                println!(
                    "[data-abort] step={s} count={data_abort_count} ESR_EL1={esr:#010x} FAR_EL1={far:#018x} ELR_EL1={elr:#018x} vector_pc={:#018x} resume_lr={:#018x}",
                    cpu.pc,
                    cpu.regs[30]
                );
            }
            reported_data_abort_count = data_abort_count;
        }
        if s >= next_progress {
            next_progress += 2_000_000;
            let pc = orch.machine().cpu[0].pc;
            let c_bytes = orch.console().tx_bytes.len();
            let irq_in = orch.irq_entry_count();
            let irq_out = orch.irq_return_count();
            println!("[progress] step {s} ({}M), PC={pc:#018x}, console_bytes={c_bytes}, irq_in={irq_in}, irq_out={irq_out}", s / 1_000_000);
            if let Some(ref path) = console_output {
                let _ = fs::write(path, &orch.console().tx_bytes);
            }
            use std::io::Write;
            std::io::stdout().flush().ok();
        }
        let cur_console_len = orch.console().tx_bytes.len();
        if cur_console_len != last_marker_check_len {
            last_marker_check_len = cur_console_len;
            if !no_marker_break && pid1_marker_seen(&orch.console().tx_bytes) {
                println!("[marker] EXACT PID-1 MARKER OBSERVED at step {s}!");
                use std::io::Write;
                std::io::stdout().flush().ok();
                break;
            }
        }
        // --save-at: snapshot as soon as the step counter reaches the target.
        if let Some(target) = save_at {
            if orch.steps() >= target {
                saved_at_step = Some(target);
                break;
            }
        }
        // --save-every: periodic auto-save for fast restart from pre-divergence.
        if let (Some(ref base), Some(every)) = (&save_snapshot, save_every) {
            if every > 0 && orch.steps() > 0 && orch.steps() % every == 0 {
                let path = format!("{}.{}", base, orch.steps());
                // T773: auto-saves use the full format (GIC state included).
                let blob = orch.snapshot_full();
                let mut out = Vec::with_capacity(8 + blob.len());
                out.extend_from_slice(&orch.steps().to_le_bytes());
                out.extend_from_slice(&blob);
                if fs::write(&path, &out).is_ok() {
                    println!("[snapshot] Auto-saved {} bytes to {} at step {}",
                             out.len(), path, orch.steps());
                }
            }
        }
    }

    let step_end = Instant::now();
    {
        let steps_done = orch.steps().saturating_sub(step_base);
        let step_secs = step_end.duration_since(step_start).as_secs_f64();
        let load_secs = step_start.duration_since(wall_start).as_secs_f64();
        let wall_secs = step_end.duration_since(wall_start).as_secs_f64();
        let s_rate = step_rate(steps_done, step_secs);
        let w_rate = step_rate(steps_done, wall_secs);
        println!(
            "[step-timing] steps={steps_done} step_secs={step_secs:.3} step_rate={s_rate:.0} load_secs={load_secs:.3} wall_to_step_end_secs={wall_secs:.3} wall_rate={w_rate:.0} ram_search=pending"
        );
    }

    // T782 Build 9 (CHS §7): emulator-side counter exports for the
    // Step 6 re-run. Env-gated so normal runs print nothing extra;
    // t768 fields are 0 unless T768_PROFILE was also set.
    if std::env::var_os("CHS_COUNTERS").is_some() {
        let c = orch.chs_counters();
        println!(
            "[chs-counters] steps={} el0_steps={} el1_steps={} tlb_lookups={} tlb_hits={} t768_fast_hit={} t768_miss={} t768_miss_buckets={:?} svc={} data_abort={} prefetch_abort={} brk={} irq_entry={} irq_return={}",
            c.steps,
            c.el0_steps,
            c.el1_steps,
            c.tlb_lookups,
            c.tlb_hits,
            c.t768_fast_hit,
            c.t768_miss,
            c.t768_miss_buckets,
            c.svc_count,
            c.data_abort_count,
            c.prefetch_abort_count,
            c.brk_count,
            c.irq_entry_count,
            c.irq_return_count
        );
    }

    orch.flush_trace();

    let futex_verdict = if futex_exact_occurrences == 1
        && futex_resume_count == 1
        && futex_mismatch_count == 0
        && pending_futex_steps.is_empty()
    {
        "PASS"
    } else {
        "FAIL"
    };
    println!(
        "[futex-vector-check] exact_occurrences={futex_exact_occurrences} resume_observed={futex_resume_count} mismatches={futex_mismatch_count} unresolved={} expected_occurrences=1 verdict={futex_verdict}",
        pending_futex_steps.len()
    );

    // Snapshot save (T773): u64 LE step-count header + snapshot_full blob
    // (full format, GIC distributor state included).
    if let Some(ref snap_path) = save_snapshot {
        let blob = orch.snapshot_full();
        let mut out = Vec::with_capacity(8 + blob.len());
        out.extend_from_slice(&orch.steps().to_le_bytes());
        out.extend_from_slice(&blob);
        fs::write(snap_path, &out).expect("failed to write snapshot file");
        println!(
            "[snapshot] Saved {} bytes to {snap_path} at step {}",
            out.len(),
            orch.steps()
        );
    }

    let steps = orch.steps();
    let pc = orch.machine().cpu[0].pc;
    if let Some(n) = dump_around {
        println!("[dump] {n} instructions around PC={pc:#018x}:");
        for (addr, word) in orch.debug_fetch_around(pc.wrapping_sub(16), n + 4) {
            match word {
                Ok(w) => println!("  {addr:#018x}: {w:#010x}"),
                Err(e) => println!("  {addr:#018x}: <fetch failed: {e}>"),
            }
        }
    }
    if let Some(ref path) = console_output {
        fs::write(path, &orch.console().tx_bytes)
            .unwrap_or_else(|e| eprintln!("Warning: failed to write console output: {e}"));
        println!("[console] Wrote {} UART bytes to {path}", orch.console().tx_bytes.len());
    }
    if dump_console {
        let bytes = &orch.console().tx_bytes;
        println!("[console] {} bytes:", bytes.len());
        if let Ok(s) = std::str::from_utf8(bytes) {
            println!("{}", s);
        } else {
            println!("<non-UTF8 output>");
        }
    }
    println!(
        "[done] Executed {steps} steps. PC={pc:#018x}, irq_in={}, irq_out={}, da_in={}, brk_in={}",
        orch.irq_entry_count(),
        orch.irq_return_count(),
        orch.data_abort_count(),
        orch.brk_count()
    );
    match halt_reason {
        Some(ref reason) => {
            println!("[halt] Reason: {reason:?}");
            // T782 Build 14: print the faulting word for an
            // Unsupported halt (same word as the lib.rs eprintln).
            if let HaltReason::Unsupported { addr, .. } = reason {
                if let Some((_, Ok(w))) = orch.debug_fetch_around(*addr, 1).into_iter().next() {
                    println!("[halt] Faulting word at {addr:#018x}: {w:#010x}");
                }
            }
            println!("[cpu] Registers at halt:");
            for r in 0..31 {
                print!("  x{:02}={:#018x}", r, orch.machine().cpu[0].regs[r]);
                if (r + 1) % 4 == 0 {
                    println!();
                }
            }
            println!();
            let cpu = &orch.machine().cpu[0];
            println!(
                "  sp={:#018x} pstate={:#010x}",
                cpu.sp,
                architectural_pstate(cpu.pstate, cpu.sysregs.daif)
            );
            let sys = &orch.machine().cpu[0].sysregs;
            println!("  ttbr0_el1={:#018x} ttbr1_el1={:#018x} tcr_el1={:#018x} sctlr_el1={:#010x}",
                     sys.ttbr0_el1, sys.ttbr1_el1, sys.tcr_el1, sys.sctlr_el1);
        }
        None if saved_at_step.is_some() => println!(
            "[snapshot] Reached --save-at step {} (saved, exiting)",
            saved_at_step.unwrap()
        ),
        None if break_captured => println!("[break] Captured one instruction at the requested PC."),
        None => println!("[limit] Step budget ({max_steps}) reached without halt"),
    }

    // Mandatory RAM search per Panic Verification Rule
    let ram = &orch.machine().ram;
    let needles: &[(&str, &[u8])] = &[
        ("Failed to allocate", b"Failed to allocate"),
        ("Kernel panic - not syncing", b"Kernel panic - not syncing"),
        ("PATHN_RAM_MARKER", b"PATHN_RAM_MARKER"),
        ("PATHN-TRACK-B", b"[PATHN-TRACK-B]"),
    ];
    // T776: --skip-ram-search omits the 4x1GiB scans; the [step-timing]
    // window already ended before this point either way.
    let ram_search_start = Instant::now();
    if skip_ram_search {
        println!("[ram-search] SKIPPED via --skip-ram-search (4x1GiB scans omitted)");
    } else {
        println!("[ram-search] Scanning 1 GiB guest RAM for panic/marker strings...");
        for (name, needle) in needles {
            let mut count = 0;
            let mut idx = 0;
            while let Some(pos) = ram[idx..].windows(needle.len()).position(|w| w == *needle) {
                let pa = RAM_BASE + (idx + pos) as u64;
                let is_rodata = (0x4008_0000..0x4168_0000).contains(&pa);
                println!("  Found '{}' at PA {pa:#010x} (rodata={is_rodata})", name);
                if !is_rodata {
                    count += 1;
                }
                idx += pos + needle.len();
            }
            if count == 0 {
                println!("  [CLEAN] No dynamic occurrences of '{}'", name);
            } else {
                println!("  [FOUND] {} dynamic occurrences of '{}'", count, name);
            }
        }
    }
    println!("[ram-search] secs={:.3} skipped={}", ram_search_start.elapsed().as_secs_f64(), skip_ram_search);

    // EL Execution Histogram
    println!(
        "[el-histogram] total_steps={steps} el0_steps={el0_steps} el1_steps={el1_steps} first_el0_step={first_el0_step:?} last_el0_pc={last_el0_pc:?}"
    );

    // Mandatory Cap Rule Verification (Track T607)
    // 1. Distinct PCs in the last 10,000 steps
    let mut pc_set = std::collections::HashSet::new();
    for &p in last_10k_pcs.iter().take(last_10k_count) {
        pc_set.insert(p);
    }
    let distinct_pcs = pc_set.len();
    println!("[cap-rule] distinct_pcs_last_10k: {distinct_pcs}");

    // 2. Jiffies (guest timer progress)
    // In ARM64 Linux 4.19, jiffies_64 is at VA 0xffffff8009546980 -> PA 0x41546980.
    // The previous probe at 0x4154e3d0 was +0x7a50 off (reading unrelated memory).
    const JIFFIES_PA: u64 = 0x4154_6980;
    const LEGACY_JIFFIES_PA: u64 = 0x4154_e3d0;
    let jiffies_offset = (JIFFIES_PA - RAM_BASE) as usize;
    let jiffies_val = if jiffies_offset + 8 <= ram.len() {
        u64::from_le_bytes(ram[jiffies_offset..jiffies_offset + 8].try_into().unwrap())
    } else {
        0
    };
    let legacy_offset = (LEGACY_JIFFIES_PA - RAM_BASE) as usize;
    let legacy_val = if legacy_offset + 8 <= ram.len() {
        u64::from_le_bytes(ram[legacy_offset..legacy_offset + 8].try_into().unwrap())
    } else {
        0
    };
    println!("[cap-rule] jiffies: {jiffies_val} ({jiffies_val:#x}) at PA {JIFFIES_PA:#x} (legacy PA {LEGACY_JIFFIES_PA:#x} reads {legacy_val})");

    // 3. UART grep result for "Run /init as init process"
    const INIT_NEEDLE: &[u8] = b"Run /init as init process";
    let init_grep = orch.console().tx_bytes.windows(INIT_NEEDLE.len()).position(|w| w == INIT_NEEDLE);
    match init_grep {
        Some(offset) => println!("[cap-rule] init_grep: found at byte offset {offset}"),
        None => println!("[cap-rule] init_grep: not found"),
    }

    if survey {
        orch.print_survey_summary();
    }

    // T774: software-TLB hit counters (env-gated; default off).
    if std::env::var_os("T774_TLB_STATS").is_some() {
        let (lookups, hits) = orch.tlb_stats();
        println!("[tlb] lookups={lookups} hits={hits}");
    }
    // T774-hotfix: fast-path profile (env-gated; default off). T768_PROFILE
    // also enables the counting in step_vcpu; this only prints it.
    if std::env::var_os("T768_PROFILE").is_some() {
        let top = orch.t768_top_words();
        println!(
            "[profile] fast_hit={} miss={} buckets={:?} top_words={:?}",
            orch.t768_fast_hit, orch.t768_miss, orch.t768_miss_buckets, top
        );
        // T776: direct IrOp miss-interpreter counts per decoded class.
        println!(
            "[interp] long_mul={} mrs_tpidr={} msr_daif={} sys_nop={} total={} alu={} shift={} mem={} sys={} branch={} q={} hvc_wfi={} t777_total={} wasm_invocations={}",
            orch.t776_interp_long_mul,
            orch.t776_interp_mrs_tpidr,
            orch.t776_interp_msr_daif,
            orch.t776_interp_sys_nop,
            orch.t776_interp_total,
            orch.t777_interp_alu,
            orch.t777_interp_shift,
            orch.t777_interp_mem,
            orch.t777_interp_sys,
            orch.t777_interp_branch,
            orch.t777_interp_q,
            orch.t777_interp_hvc_wfi,
            orch.t777_interp_total,
            orch.t777_wasm_invocations
        );
    }
}

#[cfg(test)]
mod marker_tests {
    use super::{futex_vector_matches, is_full_snapshot, pid1_marker_seen};
    use u12_orchestrator::Orchestrator;

    #[test]
    fn is_full_snapshot_detects_both_formats() {
        // T773: a full-format blob (snapshot_full) detects as full; a
        // legacy u11-only blob detects as legacy; short input is not full.
        let o = Orchestrator::new();
        let mut full = o.steps.to_le_bytes().to_vec();
        full.extend_from_slice(&o.snapshot_full());
        assert!(is_full_snapshot(&full[8..]));
        let mut legacy = o.steps.to_le_bytes().to_vec();
        legacy.extend_from_slice(&u11_snapshot::snapshot(o.machine()).0);
        assert!(!is_full_snapshot(&legacy[8..]));
        assert!(!is_full_snapshot(&[]));
        assert!(!is_full_snapshot(&[0u8; 11]));
    }

    #[test]
    fn step_rate_matches_measured_window() {
        // T776: 2,000,000 steps / 3.957 s = 505,433.4 steps/s (the
        // resume1-proof [step-timing] line printed 505,421 because its
        // step_secs was rounded to 3 decimals: true secs ~3.9571).
        let r = super::step_rate(2_000_000, 3.957);
        assert!((r - 505_433.4).abs() < 1.0, "rate {r}");
        assert_eq!(super::step_rate(2_000_000, 0.0), 0.0);
        assert_eq!(super::step_rate(0, 0.0), 0.0);
        assert_eq!(super::step_rate(100, 1.0), 100.0);
    }

    #[test]
    fn only_guest_pid1_uart_bytes_stop_the_runner() {
        let kernel_handoff = b"[    8.141321] Run /init as init process\n";
        let pid1_output = b"[PATHN-TRACK-B] ARM64 STATIC /INIT LAUNCHED (PID 1)";
        let m3_pid1_output = b"M3-PID1 T626\n";

        assert!(!pid1_marker_seen(kernel_handoff));
        assert!(pid1_marker_seen(pid1_output));
        assert!(pid1_marker_seen(m3_pid1_output));
    }

    #[test]
    fn futex_vector_requires_the_exact_esr_far_and_elr() {
        assert!(futex_vector_matches(0x9600_0005, 0, 0xffff_ff80_0825_91e4));
        assert!(!futex_vector_matches(0x9600_0005, 1, 0xffff_ff80_0825_91e4));
    }
}
