//! Full-boot verification for the UXN FetchFault fix (2026-10-04).
//!
//! After the SP-relative LDPSW fix (ea3ad6c), the kernel halted at step
//! 20,738,874 with `FetchFault { addr: 0xffffff8009456158 }`.
//!
//! Root cause: u4-mmu treated UXN (bit 54) as denying EL1 execute. The
//! kernel maps its own text UXN=1,PXN=0 (standard Linux `PAGE_KERNEL_EXEC`:
//! UXN only restricts EL0), so once the final page tables went live every
//! text fetch faulted. The manual page-table walk in `fetchfault_debug.rs`
//! proved the VA *was* mapped (L1->L2->L3 walk succeeds to PA 0x41456158);
//! only the emulator's permission check was wrong.
//!
//! Fix: `Access::Execute` is denied by PXN (bit 53) / PXNTable (bit 59)
//! only; UXN (bit 54) / UXNTable (bit 60) no longer deny execute in this
//! EL1-equivalent model.
//!
//! Per the Panic Verification Rule: any fix claim MUST include a RAM search
//! for both "Failed to allocate" and "Kernel panic - not syncing".

use std::fs;
use u12_orchestrator::{Orchestrator, StepOutcome};

// Kernel Image + DTB are host files, not repo files: resolve them from a
// candidate list so the same test runs on the sandbox and on the box.
// Precedent: vmemmap_l2_verify.rs in this directory. The in-tree DTB is
// anchored at CARGO_MANIFEST_DIR so it resolves in any worktree regardless
// of the process working directory (a bare relative path would not: cargo
// runs integration tests with cwd = the package dir).
const KERNEL_CANDIDATES: &[&str] = &[
    "/mnt/sdb1/aosp/Image",
    "/mnt/sdc3/muse/kernel-primary/guest-inputs/Image",
    "/home/hatch/workspace/.cache-aosp/Image",
];

const DTB_CANDIDATES: &[&str] = &[
    "/mnt/sdb1/wt-boot150m/guest-image/minimal-virt.dtb",
    "/home/hatch/workspace/androidwebgpu/guest-image/minimal-virt.dtb",
];

fn manifest_dtb() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../guest-image/minimal-virt.dtb")
}

fn find_file(candidates: &[&str]) -> Option<String> {
    for c in candidates {
        if std::path::Path::new(c).exists() {
            return Some(c.to_string());
        }
    }
    None
}

const KERNEL_LOAD_PA: u64 = 0x4008_0000;
const DTB_PA: u64 = 0x4820_0000;
const RAM_BASE: u64 = 0x4000_0000;
const FLAG_Z: u64 = 0x4000_0000;

// T782 Lane H: the DTB promises an initrd at 0x48000000-0x48001a00 and
// rdinit=/init. With nothing loaded there the kernel halts by design at
// ~22.37M steps (machine_halt) before any fault point, so the test
// cannot observe what it claims (adjudication
// findings-t782-translationfault-adjudication.md, Verdict:
// TEST-HARNESS ISSUE). Load the T773 golden static initramfs
// (guest-inputs/initramfs.cpio, SHA-256 49b60742..., 6,656 B -- exactly
// the DTB-claimed window) at the claimed range so the boot proceeds past
// machine_halt.
const INITRAMFS_CANDIDATES: &[&str] = &[
    "/mnt/sdc3/muse/kernel-primary/guest-inputs/initramfs.cpio",
    "/mnt/sdb1/guest-inputs/initramfs.cpio",
];
const INITRD_LOAD_PA: u64 = 0x4800_0000;
const INITRD_END_PA: u64 = 0x4800_1a00; // DTB /chosen linux,initrd-end

// machine_halt tail: the kernel deliberate self-branch at the end of
// machine_halt (0xffffff80081842c0). The emulator parks it as a WFI
// yield. A halt here means no init ran: a harness failure, not a boot
// failure.
const MACHINE_HALT_PC: u64 = 0xffffff80_0818_42c0;

// Marker the T773 static /init prints on the UART when it starts.
const PID1_MARKER: &[u8] = b"[PATHN-TRACK-B] ARM64 STATIC /INIT LAUNCHED (PID 1)";

// Step at which the kernel halted on the UXN FetchFault before the fix.
const FETCHFAULT_HALT_STEP: u64 = 20_738_874;

// D21: floor for the boot-to-init step count, re-measured under the
// patched in-tree DTB from a boot that reaches init (marker step
// 148,000,000; floor = measured step minus 8M margin for probe
// granularity + boot-path jitter).
const INIT_MARKER_STEP_FLOOR: u64 = 140_000_000;


fn find_in_ram(ram: &[u8], needle: &[u8]) -> Option<usize> {
    ram.windows(needle.len()).position(|w| w == needle)
}

#[test]
fn test_full_boot_past_fetchfault_halt_no_panic() {
    let kernel_path = find_file(KERNEL_CANDIDATES).expect("kernel Image not found");
    let dtb_path = Some(manifest_dtb())
        .filter(|p| p.exists())
        .map(|p| p.to_string_lossy().into_owned())
        .or_else(|| find_file(DTB_CANDIDATES))
        .expect("DTB not found");
    let kernel_bytes = fs::read(&kernel_path).expect("kernel Image not found");
    let dtb_bytes = fs::read(&dtb_path).expect("DTB not found");
    let initramfs_path =
        find_file(INITRAMFS_CANDIDATES).expect("initramfs not found (T773 golden static initramfs.cpio)");
    let initramfs_bytes = fs::read(&initramfs_path).expect("initramfs not found");
    assert!(
        INITRD_LOAD_PA + initramfs_bytes.len() as u64 <= INITRD_END_PA,
        "initramfs ({} bytes) overflows the DTB-claimed initrd window 0x48000000-0x48001a00",
        initramfs_bytes.len()
    );
    let mut orch = Orchestrator::new();
    orch.set_guest_quirks_enabled(true);
    {
        let k_off = (KERNEL_LOAD_PA - RAM_BASE) as usize;
        orch.machine_mut().ram[k_off..k_off + kernel_bytes.len()].copy_from_slice(&kernel_bytes);
        let d_off = (DTB_PA - RAM_BASE) as usize;
        orch.machine_mut().ram[d_off..d_off + dtb_bytes.len()].copy_from_slice(&dtb_bytes);
        let i_off = (INITRD_LOAD_PA - RAM_BASE) as usize;
        orch.machine_mut().ram[i_off..i_off + initramfs_bytes.len()]
            .copy_from_slice(&initramfs_bytes);
    }
    {
        let cpu = &mut orch.machine_mut().cpu[0];
        cpu.pc = KERNEL_LOAD_PA;
        cpu.sp = 0;
        cpu.regs = [0; 31];
        cpu.regs[0] = DTB_PA;
        cpu.regs[4] = KERNEL_LOAD_PA;
        cpu.pstate = FLAG_Z;
    }

    let max_steps = 160_000_000u64;
    let mut halted_at = None;
    for _ in 0..max_steps {
        match orch.step_vcpu() {
            StepOutcome::Continue => {}
            other => {
                halted_at = Some(other);
                break;
            }
        }
    }
    let steps = orch.steps();
    let pc = orch.machine().cpu[0].pc;
    let uart = &orch.console().tx_bytes;
    println!("booted {} steps, halt: {:?}, pc={:#x}", steps, halted_at, pc);
    println!("UART: {} bytes", uart.len());
    println!(
        "UART tail: {}",
        String::from_utf8_lossy(&uart[uart.len().saturating_sub(2000)..])
    );
    // A halt at the machine_halt tail means no init ran: the kernel
    // halted by design because there was no init to run. Fail with the
    // harness cause, not a boot verdict.
    assert!(
        pc != MACHINE_HALT_PC,
        "kernel halted: no init (halt pc {:#x} is the machine_halt tail; the initramfs did not run)",
        pc
    );
    // Positive control: init must have run. Without it a steps-gate pass
    // would be vacuous (the boot could have taken a path that never
    // reaches the fault point).
    let pid1 = uart
        .windows(PID1_MARKER.len())
        .any(|w| w == PID1_MARKER);
    println!("PID1 marker in UART: {}", pid1);
    assert!(
        pid1,
        "init did not run: PID1 marker not in UART ({} bytes captured)",
        uart.len()
    );

    // Must have proceeded past the old FetchFault halt point.
    assert!(
        steps > FETCHFAULT_HALT_STEP,
        "boot did not pass the FetchFault halt point ({} steps)",
        steps
    );

    // D21 re-measured threshold: the PID1 marker lands at step
    // 148,000,000 under the patched in-tree DTB (scratch probe
    // b21-marker-probe-patched-dtb3.log, 1M-step granularity, so the
    // true marker step is in (147M, 148M]). The floor is the measured
    // step minus an 8M margin. A boot that stalls at ~46M (no timer)
    // or halts at 22.37M (machine_halt, no init) cannot pass this;
    // the old sub-22.37M halt-step constants pass vacuously on such
    // boots and are kept only as the historical fault-point record.
    assert!(
        steps > INIT_MARKER_STEP_FLOOR,
        "boot did not run to the init marker region ({} steps; marker measured at 148M)",
        steps
    );

    // MANDATORY RAM search for panic strings (formatted-message forms, not
    // the printk format strings that always live in .rodata).
    let ram = &orch.machine().ram;
    let fail_alloc = find_in_ram(ram, b"Failed to allocate 0x");
    let kernel_panic = find_in_ram(ram, b"Kernel panic - not syncing: Failed");

    if let Some(off) = fail_alloc {
        let end = (off + 120).min(ram.len());
        println!(
            "FOUND 'Failed to allocate' at RAM offset {:#x}: {:?}",
            off,
            String::from_utf8_lossy(&ram[off..end])
        );
    }
    if let Some(off) = kernel_panic {
        let end = (off + 120).min(ram.len());
        println!(
            "FOUND 'Kernel panic' at RAM offset {:#x}: {:?}",
            off,
            String::from_utf8_lossy(&ram[off..end])
        );
    }

    assert!(fail_alloc.is_none(), "'Failed to allocate 0x' found in RAM");
    assert!(
        kernel_panic.is_none(),
        "'Kernel panic - not syncing: Failed' found in RAM"
    );
    println!(
        "RAM SEARCH CLEAN: no panic strings after {} steps (past FetchFault halt)",
        steps
    );
}
