//! bench-lib-t781c.rs — T781c-adapted bench crate lib (template).
//! Behaviour identical to bench-lib-t781b.rs (repaired 2026-12-01);
//! names and step numbers only. The T781b template is the source of
//! truth for set_block + uart_text + PID1-only scan_markers.
//! Base: t780/build/t780-bench/src/lib.rs (221 lines, T755 attempt-2 harness).
//! Repair 2026-12-01 (expert review #31, 4 bugs):
//!   1. set_block(slot, data, read_only) added (was lane work; the script
//!      failed fast without it) — implemented as
//!      orch.blks.push(VirtioBlk::new_mem(slot_base(slot), slot_irq(slot),
//!      data.to_vec(), read_only)).
//!   2. uart_text() export added (full-UART mount/jar verification in CHS).
//!   3. MARKER_KERNEL_INIT removed from scan_markers(): the kernel line
//!      "Run /init as init process" prints BEFORE /init executes any EL0
//!      instruction — stopping there false-greens a SIGSEGV'd /init.
//!      The bench now stops only on MARKER_PID1 ([PATHN-TRACK-B]) / M3-PID1.
//! Applied by chs-bench-t781c.sh after copying the T780 crate template;
//! the script's `fn set_block` grep is the guard (exit 3 if absent).
//!
//! T755 attempt-2 benchmark harness (re-based on rust-base 1c684ee).
//! Boots the CONTRACT kernel+initrd+DTB under the real u12 Orchestrator
//! (WasmiExecutor — the only wasm32-capable backend; wasmtime is cfg'd out
//! on wasm32 per u12 Cargo.toml) inside WASM. This is the DIRECT Linux
//! execution path: the real kernel image stepped by the real Orchestrator.
//! NOT web-host's pathn-sh toy guest (10k steps to a prompt).
//!
//! Boot protocol mirrors units/u12-orchestrator/src/bin/run_kernel.rs
//! EXACTLY (1c684ee): kernel at RAM_BASE+0x80000 (TEXT_OFFSET), pc =
//! RAM_BASE+0x80000, sp=0, regs[4]=entry, pstate=0x4000_0005 (EL1h, Z),
//! initrd at 0x4800_0000, DTB at 0x4B40_0000 (T790: matches run_kernel
//! DTB_LOAD_ADDR; the old 0x4820_0000 sat inside the real 52,936,008 B
//! initramfs, which ends at 0x4B27BD48, so the DTB overwrote CPIO bytes),
//! x0=DTB. Raw DTB used as-is
//! (t741-modified is 2049 B >= 2000, so the QEMU-runtime-DTB swap in
//! run_kernel.rs does not trigger). guest_quirks OFF (native default).
//! Markers scanned: the native runner's PID-1 markers ONLY
//! ([PATHN-TRACK-B] + M3-PID1). The kernel's "Run /init as init process"
//! line is DELIBERATELY NOT scanned: it prints BEFORE /init executes a
//! single EL0 instruction (slim-uart2.log: 8.116s, 9 ms before the SIGSEGV
//! at 8.125s), so stopping there would false-green a SIGSEGV'd /init.
//! T781b repair 2026-12-01 (expert #31 bug 4) — history. Marker scan is
//! INCREMENTAL (watermark) — attempt 1 re-scanned the whole UART buffer
//! after every step (O(n^2) once the kernel prints).

use pathn_contracts::execution::BlockExecutor;
use u12_orchestrator::{Orchestrator, StepOutcome, RAM_BASE};
use u12_orchestrator::virtio_blk::{slot_base, slot_irq, VirtioBlk};
use u15_exec_wasmi::WasmiExecutor;
use wasm_bindgen::prelude::*;

pub const TEXT_OFFSET: u64 = 0x80000;
pub const INITRD_LOAD_PA: u64 = 0x4800_0000;
/// T790: 0x4B40_0000, clear of the real initramfs end (0x4B27BD48 for
/// the 52,936,008 B image at INITRD_LOAD_PA). Was 0x4820_0000, inside
/// the initramfs: the DTB copy overwrote CPIO bytes.
pub const DTB_LOAD_PA: u64 = 0x4B40_0000;
pub const MARKER_PID1: &[u8] = b"[PATHN-TRACK-B] ARM64 STATIC /INIT LAUNCHED (PID 1)";
pub const MARKER_M3: &[u8] = b"M3-PID1 ";

/// Simplefb framebuffer base on the contract DTB (bridge spec section 1.1).
pub const FB_BASE: u64 = 0x5F000000;
/// The only v1 framebuffer pixel format (spec section 1.2): `a8b8g8r8`
/// bytes in little-endian guest memory are R, G, B, A — exactly
/// `rgba8unorm`. Anything else is `unsupported-format`: fail fast, never
/// present garbage.
pub const FB_FORMAT: &str = "a8b8g8r8";
/// T780: mirror run_kernel's T759 patch - rewrite /chosen
/// linux,initrd-start/end (u64 BE) in the in-RAM DTB copy so the kernel
/// unpacks the initramfs from the loader window (0x48000000). The raw
/// DTB file carries the stale QEMU range (0x110000000), which the engine
/// does not back; without this the guest faults at the unpack
/// (TranslationFault va 0x110000000, CHS golden run 1).
fn patch_chosen_initrd(dtb: &mut [u8], start: u64, end: u64) -> Result<(), String> {
    fn be32(b: &[u8], o: usize) -> u32 {
        u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
    }
    if dtb.len() < 40 {
        return Err("DTB too small for FDT header".into());
    }
    if be32(dtb, 0) != 0xd00dfeed {
        return Err("bad FDT magic".into());
    }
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
                    .ok_or("unterminated FDT node name")?;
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
                    .ok_or("unterminated FDT property name")?;
                let prop = String::from_utf8_lossy(&dtb[prop_start..prop_end]).into_owned();
                let val_off = pos + 12;
                if path.len() == 2
                    && path[1] == "chosen"
                    && (prop == "linux,initrd-start" || prop == "linux,initrd-end")
                {
                    if len != 8 {
                        return Err("initrd prop is not u64".into());
                    }
                    let v = if prop == "linux,initrd-start" { start } else { end };
                    dtb[val_off..val_off + 8].copy_from_slice(&v.to_be_bytes());
                    patched += 1;
                }
                pos = val_off + ((len + 3) / 4) * 4;
            }
            4 => pos += 4,
            9 => break,
            _ => return Err("unknown FDT token".into()),
        }
    }
    if patched != 2 {
        return Err("patched less than 2 initrd props in /chosen".into());
    }
    Ok(())
}


/// Framebuffer geometry parsed from the DTB passed to `Bench::new`.
/// wasm-bindgen exposes the public fields as JS properties, so JS reads
/// `bench.fb_geometry().width` etc. — the shape spec section 1.4 sketches.
/// (`base` is a u64, so JS sees a BigInt; the display page converts with
/// `Number(geo.base)` before putting it in JSON.)
#[wasm_bindgen]
pub struct FbGeometry {
    pub base: u64,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
}

fn fb_cstr(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&c| c == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

/// Parse the simplefb geometry out of DTB bytes (spec section 1.1).
/// Fail fast unless ALL of these hold: node `/chosen/framebuffer@5f000000`
/// with `compatible = simple-framebuffer`, `status = okay` (absent status
/// also means okay, per the DTB convention), `reg` base == 0x5F000000,
/// `reg` size == stride * height, `stride >= width * 4`, `width > 0`,
/// `height > 0`, `format = a8b8g8r8` (v1 supports this format ONLY).
/// Reference instance (t781-modified.dtb, SHA 03b76009b3b4): 1280x720,
/// stride 5120, 3,686,400 bytes/frame. FDT walk mirrors the existing
/// `patch_chosen_initrd` token loop above.
fn parse_fb_geometry(dtb: &[u8]) -> Result<FbGeometry, String> {
    fn be32(b: &[u8], o: usize) -> u32 {
        u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
    }
    fn be64(b: &[u8], o: usize) -> u64 {
        u64::from_be_bytes([
            b[o], b[o + 1], b[o + 2], b[o + 3], b[o + 4], b[o + 5], b[o + 6], b[o + 7],
        ])
    }
    if dtb.len() < 40 {
        return Err("fb: DTB too small for FDT header".into());
    }
    if be32(dtb, 0) != 0xd00dfeed {
        return Err("fb: bad FDT magic".into());
    }
    let off_struct = be32(dtb, 8) as usize;
    let off_strings = be32(dtb, 12) as usize;
    if off_struct >= dtb.len() || off_strings > dtb.len() {
        return Err("fb: FDT offsets out of range".into());
    }
    let mut pos = off_struct;
    let mut path: Vec<String> = Vec::new();
    let mut found = false;
    let mut compatible: Option<String> = None;
    let mut status: Option<String> = None;
    let mut format: Option<String> = None;
    let mut reg: Option<(u64, u64)> = None;
    let mut width: Option<u32> = None;
    let mut height: Option<u32> = None;
    let mut stride: Option<u32> = None;
    while pos + 4 <= off_strings {
        match be32(dtb, pos) {
            1 => {
                let name_start = pos + 4;
                let name_end = dtb[name_start..off_strings]
                    .iter()
                    .position(|&c| c == 0)
                    .map(|i| name_start + i)
                    .ok_or("fb: unterminated FDT node name")?;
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
                    .ok_or("fb: unterminated FDT property name")?;
                let prop = String::from_utf8_lossy(&dtb[prop_start..prop_end]).into_owned();
                let val_off = pos + 12;
                if val_off + len > dtb.len() {
                    return Err("fb: FDT property overruns DTB".into());
                }
                // The FDT root node has an empty name, so the path to the
                // node is ["", "chosen", "framebuffer@5f000000"] (length 3),
                // not length 2. (Patch defect, fixed in this lane: the draft
                // assumed the root name is not pushed onto the path, so
                // `found` stayed false on the real DTB and fb_geometry()
                // always failed with "no /chosen/framebuffer node".)
                let in_fb = path.len() == 3
                    && path[0].is_empty()
                    && path[1] == "chosen"
                    && path[2] == "framebuffer@5f000000";
                if in_fb {
                    found = true;
                    match prop.as_str() {
                        "compatible" => compatible = Some(fb_cstr(&dtb[val_off..val_off + len])),
                        "status" => status = Some(fb_cstr(&dtb[val_off..val_off + len])),
                        "format" => format = Some(fb_cstr(&dtb[val_off..val_off + len])),
                        "reg" => {
                            if len != 16 {
                                return Err("fb: framebuffer reg is not 2x u64".into());
                            }
                            reg = Some((be64(dtb, val_off), be64(dtb, val_off + 8)));
                        }
                        "width" => {
                            if len != 4 {
                                return Err("fb: width is not u32".into());
                            }
                            width = Some(be32(dtb, val_off));
                        }
                        "height" => {
                            if len != 4 {
                                return Err("fb: height is not u32".into());
                            }
                            height = Some(be32(dtb, val_off));
                        }
                        "stride" => {
                            if len != 4 {
                                return Err("fb: stride is not u32".into());
                            }
                            stride = Some(be32(dtb, val_off));
                        }
                        _ => {}
                    }
                }
                pos = val_off + ((len + 3) / 4) * 4;
            }
            4 => pos += 4,
            9 => break,
            _ => return Err("fb: unknown FDT token".into()),
        }
    }
    if !found {
        return Err("fb: no /chosen/framebuffer node in DTB".into());
    }
    let compatible = compatible.ok_or("fb: framebuffer node has no compatible")?;
    if compatible != "simple-framebuffer" {
        return Err(format!("fb: unsupported compatible {compatible}"));
    }
    if let Some(status) = status {
        if status != "okay" {
            return Err(format!("fb: framebuffer status is {status}, not okay"));
        }
    }
    let format = format.ok_or("fb: framebuffer node has no format")?;
    if format != FB_FORMAT {
        return Err(format!(
            "fb: unsupported-format {format} (v1 supports a8b8g8r8 only)"
        ));
    }
    let (base, size) = reg.ok_or("fb: framebuffer node has no reg")?;
    if base != FB_BASE {
        return Err(format!("fb: bad-geometry base {base:#x} != 0x5f000000"));
    }
    let width = width.ok_or("fb: framebuffer node has no width")?;
    let height = height.ok_or("fb: framebuffer node has no height")?;
    let stride = stride.ok_or("fb: framebuffer node has no stride")?;
    if width == 0 || height == 0 {
        return Err("fb: bad-geometry zero width/height".into());
    }
    let row_bytes = width
        .checked_mul(4)
        .ok_or("fb: bad-geometry width overflows")?;
    if stride < row_bytes {
        return Err(format!("fb: bad-geometry stride {stride} < width*4"));
    }
    if size != stride as u64 * height as u64 {
        return Err(format!(
            "fb: bad-geometry reg size {size} != stride*height"
        ));
    }
    Ok(FbGeometry { base, width, height, stride })
}

#[wasm_bindgen]
pub struct Bench {
    orch: Orchestrator,
    dtb: Vec<u8>,
    marker_found: bool,
    marker_which: String,
    halt_reason: String,
    scanned_len: usize,
}

#[wasm_bindgen]
impl Bench {
    #[wasm_bindgen(constructor)]
    pub fn new(kernel: &[u8], initrd: &[u8], dtb: &[u8]) -> Result<Bench, JsValue> {
        console_error_panic_hook::set_once();
        let executor: Box<dyn BlockExecutor> = Box::new(WasmiExecutor::new());
        let mut orch = Orchestrator::with_executor(executor);
        // CHS counters (findings-t782-chs-mips-gap.md sec 7 item 2):
        // enable t768 fast-hit/miss counting in the wasm build. The
        // T768_PROFILE env gate never fires on wasm32, so the emulator
        // side must provide set_t768_profile (PENDING, Build 9 lane).
        orch.set_t768_profile(true);
        let ram = &mut orch.machine_mut().ram;
        let k_off = TEXT_OFFSET as usize;
        if k_off + kernel.len() > ram.len() {
            return Err(JsValue::from_str("kernel does not fit in RAM"));
        }
        ram[k_off..k_off + kernel.len()].copy_from_slice(kernel);
        // T790: initrd must not run into the DTB window.
        assert!(
            INITRD_LOAD_PA + initrd.len() as u64 <= DTB_LOAD_PA,
            "initrd end {:#x} overlaps DTB_LOAD_PA {:#x}",
            INITRD_LOAD_PA + initrd.len() as u64,
            DTB_LOAD_PA
        );
        let i_off = (INITRD_LOAD_PA - RAM_BASE) as usize;
        if i_off + initrd.len() > ram.len() {
            return Err(JsValue::from_str("initrd does not fit in RAM"));
        }
        ram[i_off..i_off + initrd.len()].copy_from_slice(initrd);
        let d_off = (DTB_LOAD_PA - RAM_BASE) as usize;
        if d_off + dtb.len() > ram.len() {
            return Err(JsValue::from_str("dtb does not fit in RAM"));
        }
        ram[d_off..d_off + dtb.len()].copy_from_slice(dtb);
        // T780: patch the in-RAM DTB's initrd range to the loader window.
        patch_chosen_initrd(
            &mut ram[d_off..d_off + dtb.len()],
            INITRD_LOAD_PA,
            INITRD_LOAD_PA + initrd.len() as u64,
        )
        .map_err(|e: String| JsValue::from_str(&e))?;
        let cpu = &mut orch.machine_mut().cpu[0];
        cpu.pc = RAM_BASE + TEXT_OFFSET;
        cpu.sp = 0;
        cpu.regs = [0; 31];
        cpu.regs[4] = RAM_BASE + TEXT_OFFSET;
        cpu.regs[0] = DTB_LOAD_PA;
        cpu.pstate = 0x4000_0005;
        Ok(Bench { orch, dtb: dtb.to_vec(), marker_found: false, marker_which: String::new(), halt_reason: String::new(), scanned_len: 0 })
    }

    /// Attach a block device BEFORE the first step_batch.
    /// bench-t781c.html calls set_block(8, system, true),
    /// set_block(9, vendor, true), set_block(10, userdata, false).
    /// Mirrors run_kernel.rs --blk attach (orch.blks.push(dev)).
    /// Slots: 8 system ro (0x0A001000, IRQ 56), 9 vendor ro
    /// (0x0A001200, IRQ 57), 10 userdata rw (0x0A001400, IRQ 58).
    pub fn set_block(&mut self, slot: u32, data: Vec<u8>, read_only: bool) {
        // T790: data arrives owned (wasm-bindgen copied the JS Uint8Array
        // into wasm memory once); move it, no second to_vec() copy.
        let dev = VirtioBlk::new_mem(slot_base(slot), slot_irq(slot), data, read_only);
        self.orch.blks.push(dev);
    }

    /// Full UART text (mount/jar verification in CHS; mounts are
    /// gate-proven natively in Step 5 — this is best-effort in CHS).
    pub fn uart_text(&self) -> String {
        String::from_utf8_lossy(&self.orch.console().tx_bytes).into_owned()
    }

    /// Framebuffer geometry from the DTB passed to `Bench::new` (spec
    /// sections 1.1/1.5). Fails fast unless the DTB carries a
    /// `simple-framebuffer` node with `status = okay`, `reg` base
    /// 0x5F000000, `reg` size == stride * height, and format `a8b8g8r8`
    /// (v1 only). Reference instance: 1280x720, stride 5120.
    pub fn fb_geometry(&self) -> Result<FbGeometry, JsValue> {
        parse_fb_geometry(&self.dtb).map_err(|e| JsValue::from_str(&e))
    }

    /// Framebuffer pixel format as a string (spec section 1.5).
    /// NOTE (patch defect, fixed in this lane): wasm-bindgen 0.2.129
    /// cannot express a String struct field (`String` is not `Copy`;
    /// `&str` lacks `FromWasmAbi`), so the format travels via this
    /// method, not as a `FbGeometry` field. The value is always
    /// `FB_FORMAT`: `parse_fb_geometry` already failed fast on any
    /// other format before this returns.
    pub fn fb_format(&self) -> Result<String, JsValue> {
        parse_fb_geometry(&self.dtb).map_err(|e| JsValue::from_str(&e))?;
        Ok(FB_FORMAT.to_string())
    }

    /// Copy `stride * height` bytes starting at the framebuffer base out
    /// of emulator RAM into `out` (spec section 1.5). Copy semantics: the
    /// bytes are a snapshot at call time; the caller owns the buffer.
    /// Call ONLY at `step_batch` boundaries (section 1.3) — a mid-batch
    /// read can tear. Errors if `out.len() != stride * height` or the
    /// base lies outside the RAM window (defensive — never on the
    /// contract DTB). The framebuffer is plain RAM at 0x5F000000, so no
    /// guest-side change is needed.
    pub fn fb_read(&self, out: &mut [u8]) -> Result<(), JsValue> {
        let geo = parse_fb_geometry(&self.dtb).map_err(|e| JsValue::from_str(&e))?;
        let want = geo.stride as usize * geo.height as usize;
        if out.len() != want {
            return Err(JsValue::from_str(&format!(
                "fb_read: out.len() {} != stride*height {want}",
                out.len()
            )));
        }
        if geo.base < RAM_BASE {
            return Err(JsValue::from_str("fb_read: framebuffer below RAM_BASE"));
        }
        let ram = &self.orch.machine().ram;
        let off = (geo.base - RAM_BASE) as usize;
        let end = off
            .checked_add(want)
            .ok_or("fb_read: framebuffer range overflows")?;
        if end > ram.len() {
            return Err(JsValue::from_str("fb_read: framebuffer outside RAM window"));
        }
        out.copy_from_slice(&ram[off..end]);
        Ok(())
    }

    /// Test hook for the Stage 5 display verification (spec section 3.1):
    /// write bytes into guest RAM at a physical address. The spec assumes
    /// a host RAM-write path; none existed in the bench API, so this lane
    /// adds the minimal bounds-checked hook. Never called by the bench or
    /// display pages; used only by the display test pages (unit pattern
    /// write, integration sentinel). Errors if the range lies outside
    /// the RAM window (checked arithmetic, no underflow).
    pub fn test_write_ram(&mut self, pa: u64, data: &[u8]) -> Result<(), JsValue> {
        if pa < RAM_BASE {
            return Err(JsValue::from_str("test_write_ram: address below RAM_BASE"));
        }
        let ram = &mut self.orch.machine_mut().ram;
        let off = (pa - RAM_BASE) as usize;
        let end = off
            .checked_add(data.len())
            .ok_or("test_write_ram: range overflows")?;
        if end > ram.len() {
            return Err(JsValue::from_str("test_write_ram: range outside RAM window"));
        }
        ram[off..end].copy_from_slice(data);
        Ok(())
    }

    fn scan_markers(&mut self) {
        let tx = &self.orch.console().tx_bytes;
        if tx.len() <= self.scanned_len && !self.marker_found {
            return;
        }
        // A marker may straddle the previously-scanned boundary: start the
        // window one byte before the earliest possible straddle start for
        // EACH marker (T782 O2: MARKER_PID1 is 51 bytes; the old shared
        // MAX_MARKER_LEN=48 window started at scanned_len-47, so a marker
        // starting at scanned_len-48..50 could never match - the b17b run
        // carried the marker in UART yet reported marker_found=false).
        for m in [MARKER_PID1, MARKER_M3] {
            if find_marker(tx, self.scanned_len, m).is_some() {
                self.marker_found = true;
                self.marker_which = String::from_utf8_lossy(m).into_owned();
                break;
            }
        }
        self.scanned_len = tx.len();
    }

    /// Step up to n vCPU steps. Returns steps actually executed in this call.
    /// Stops early on Halted / WfiYield / marker. T790: a WfiYield only
    /// ends this batch (yield); it must NOT latch halt_reason, or halted()
    /// stays true forever and the JS loop can never resume after WFI.
    /// Only a real Halted outcome latches halt_reason.
    pub fn step_batch(&mut self, n: u32) -> u32 {
        let mut done: u32 = 0;
        for _ in 0..n {
            match self.orch.step_vcpu() {
                StepOutcome::Continue => { done += 1; }
                StepOutcome::WfiYield { addr: _ } => {
                    // Yield only: do not poison halted() (T790).
                    break;
                }
                StepOutcome::Halted(reason) => {
                    self.halt_reason = format!("{reason:?}");
                    break;
                }
            }
            // Check markers cheaply: only when UART grew.
            if self.orch.console().tx_bytes.len() != self.scanned_len {
                self.scan_markers();
                if self.marker_found { break; }
            }
        }
        done
    }

    pub fn steps(&self) -> f64 { self.orch.steps() as f64 }
    pub fn marker_found(&self) -> bool { self.marker_found }
    pub fn marker_which(&self) -> String { self.marker_which.clone() }
    pub fn halted(&self) -> bool { self.orch.halted().is_some() || !self.halt_reason.is_empty() }
    pub fn halt_reason(&self) -> String {
        if let Some(h) = self.orch.halted() { return format!("{h:?}"); }
        self.halt_reason.clone()
    }
    pub fn pc(&self) -> String { format!("{:#x}", self.orch.machine().cpu[0].pc) }
    pub fn uart_len(&self) -> usize { self.orch.console().tx_bytes.len() }
    pub fn uart_tail(&self, n: usize) -> String {
        let tx = &self.orch.console().tx_bytes;
        let from = tx.len().saturating_sub(n);
        String::from_utf8_lossy(&tx[from..]).into_owned()
    }
    pub fn block_cache_len(&self) -> usize { self.orch.block_cache_len() }
    pub fn irq_in(&self) -> f64 { self.orch.irq_entry_count() as f64 }
    pub fn irq_out(&self) -> f64 { self.orch.irq_return_count() as f64 }
    /// CHS counter exports (findings-t782-chs-mips-gap.md sec 7 item 2).
    /// Splits the residual +56.11 ns/step between TLB pressure and
    /// slow-path rate. f64 return type matches the existing irq_in /
    /// irq_out exports (wasm_bindgen cannot export u64 directly).
    /// Provenance of each Orchestrator source (Build 8 worktree,
    /// units/u12-orchestrator/src/lib.rs):
    ///   EXISTS: tlb_stats() (1577), svc_count() (1316),
    ///   prefetch_abort_count() (1311), data_abort_count() (1301),
    ///   brk_count() (1306), irq_entry_count() (1291),
    ///   irq_return_count() (1296).
    ///   PENDING (Build 9 lane adds): t768_fast_hit() / t768_miss()
    ///   getters (fields exist as pub u64, lib.rs ~843-846, env-gated
    ///   by T768_PROFILE, lib.rs:1090 -- see set_t768_profile above),
    ///   el0_steps() / el1_steps() (NO EL-split counter exists in
    ///   Build 8 source; lane adds counters incremented in step_vcpu
    ///   from the current EL), current_el() (instantaneous EL for
    ///   per-sample EL in bench-t781c.html).
    pub fn tlb_lookups(&self) -> f64 { self.orch.tlb_stats().0 as f64 }
    pub fn tlb_hits(&self) -> f64 { self.orch.tlb_stats().1 as f64 }
    pub fn t768_fast_hit(&self) -> f64 { self.orch.t768_fast_hit() as f64 }
    pub fn t768_miss(&self) -> f64 { self.orch.t768_miss() as f64 }
    pub fn el0_steps(&self) -> f64 { self.orch.el0_steps() as f64 }
    pub fn el1_steps(&self) -> f64 { self.orch.el1_steps() as f64 }
    pub fn el(&self) -> u32 { self.orch.current_el() }
    pub fn svc_count(&self) -> f64 { self.orch.svc_count() as f64 }
    pub fn prefetch_abort_count(&self) -> f64 { self.orch.prefetch_abort_count() as f64 }
    pub fn data_abort_count(&self) -> f64 { self.orch.data_abort_count() as f64 }
    pub fn brk_count(&self) -> f64 { self.orch.brk_count() as f64 }
}

/// Pure marker scan over a UART byte window (unit-testable; scan_markers
/// is the wasm-facing wrapper over the live console buffer). Returns the
/// start offset of the first occurrence of `m`, or None. The window
/// starts at `scanned_len - (m.len() - 1)` so a marker straddling the
/// previously-scanned boundary is still found.
fn find_marker(tx: &[u8], scanned_len: usize, m: &[u8]) -> Option<usize> {
    if tx.len() < m.len() {
        return None;
    }
    let start = scanned_len.saturating_sub(m.len() - 1);
    let end = tx.len() - m.len() + 1;
    (start..end).find(|&i| &tx[i..i + m.len()] == m)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uart_with_marker_at(pos: usize) -> Vec<u8> {
        let mut tx = vec![b'A'; pos];
        tx.extend_from_slice(MARKER_PID1);
        tx.extend_from_slice(b"\r\n");
        tx
    }

    #[test]
    fn pid1_found_at_every_straddle_offset() {
        // Marker starts at byte 100; the previous scan had already seen
        // k bytes of it (k = scanned_len - 100). The old 48-byte window
        // missed k = 48, 49, 50 (b17b false negative); the fix finds all.
        let tx = uart_with_marker_at(100);
        for k in 0..=50usize {
            assert_eq!(
                find_marker(&tx, 100 + k, MARKER_PID1),
                Some(100),
                "straddle k={k}"
            );
        }
    }

    #[test]
    fn pid1_found_when_fully_new() {
        let tx = uart_with_marker_at(100);
        assert_eq!(find_marker(&tx, 100, MARKER_PID1), Some(100));
        assert_eq!(find_marker(&tx, 0, MARKER_PID1), Some(100));
    }

    #[test]
    fn pid1_absent_returns_none() {
        let tx = b"boot log with no marker\r\n".to_vec();
        assert_eq!(find_marker(&tx, 0, MARKER_PID1), None);
        assert_eq!(find_marker(&tx, tx.len(), MARKER_PID1), None);
    }

    #[test]
    fn m3_marker_straddle() {
        let mut tx = vec![b'B'; 50];
        tx.extend_from_slice(MARKER_M3);
        tx.extend_from_slice(b"tail");
        for k in 0..=7usize {
            assert_eq!(find_marker(&tx, 50 + k, MARKER_M3), Some(50), "k={k}");
        }
    }

    /// Pre-fix window (scanned_len - 47) reproduced verbatim.
    fn old_find_marker(tx: &[u8], scanned_len: usize, m: &[u8]) -> Option<usize> {
        if tx.len() < m.len() {
            return None;
        }
        let start = scanned_len.saturating_sub(48 - 1);
        let end = tx.len() - m.len() + 1;
        (start..end).find(|&i| &tx[i..i + m.len()] == m)
    }

    #[test]
    fn old_window_misses_straddle_48_to_50() {
        // Proves the straddle tests above are sensitive to the defect:
        // the old window misses exactly k = 48, 49, 50 and finds k = 47.
        let tx = uart_with_marker_at(100);
        for k in 48..=50usize {
            assert_eq!(old_find_marker(&tx, 100 + k, MARKER_PID1), None, "k={k}");
        }
        assert_eq!(old_find_marker(&tx, 100 + 47, MARKER_PID1), Some(100));
    }
}
