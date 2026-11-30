//! U15-exec-wasmi: the portable [`BlockExecutor`] backend (wasmi 2).
//!
//! Pure-Rust interpreter — the only engine here that runs on
//! `wasm32-unknown-unknown`, which is why the browser host uses it. Same
//! module shape (U3-G1), same import contract, same trap semantics as the
//! wasmtime backend; only the engine differs.
//!
//! Import contract (U3-G1), mirrored from the wasmtime backend:
//! - `env.mem_load(i64, i64) -> i64`, `env.mem_store(i64, i64, i64) -> ()`,
//!   `env.wfi() -> ()`
//! - 31 mutable `i64` globals `env.r0`..`env.r30` (checkpoint regs in, read
//!   them back out after the call)
//! - exported `run() -> i64`; its return value IS the exit address.
//!
//! Host-side [`HostOps`] errors are wrapped in [`HostMsg`] and mapped to
//! `wasmi::Error` at the import boundary so traps keep their messages; the
//! backend returns `Err("trap: ...")` on any trap, exactly like the
//! wasmtime backend.

use pathn_contracts::cpu::WasmModule;
use pathn_contracts::execution::{BlockExecutor, HostOps};
use std::collections::HashMap;
use wasmi::errors::HostError;
use wasmi::{
    Caller, Engine, Error, Global, Instance, Linker, Module, Mutability, Store, TypedFunc,
    Val,
};

/// Portable wasmi-backed executor (native + wasm32). Owns the engine and
/// the bytes-keyed compile cache.
pub struct WasmiExecutor {
    engine: Engine,
    cache: HashMap<Vec<u8>, Module>,
    /// T774: one persistent wasmi Store + Linker + 31 checkpoint globals,
    /// built once in new(). The per-miss Store::new + Linker::new + 10
    /// func_wrap + 31 Global::new/define rebind is gone from run_block.
    store: Store<TrackingHost>,
    linker: Linker<TrackingHost>,
    globals: [Global; 31],
    /// T774-hotfix #19.2: instantiated (Instance, TypedFunc) per
    /// module bytes. Instantiating on every call grew the store
    /// without bound; now each distinct module instantiates once.
    instances: HashMap<Vec<u8>, (Instance, TypedFunc<(), i64>)>,
}

impl WasmiExecutor {
    pub fn new() -> Self {
        let engine = Engine::default();
        let mut linker =
            Self::build_linker(&engine).expect("T774: persistent linker build failed");
        let mut store = Store::new(
            &engine,
            TrackingHost {
                ops: None,
                wfi_seen: false,
            },
        );
        let mut v = Vec::with_capacity(31);
        for i in 0..31 {
            let g = Global::new(&mut store, Val::I64(0), Mutability::Var);
            linker
                .define("env", &format!("r{i}"), g)
                .expect("T774: define checkpoint global");
            v.push(g);
        }
        let globals: [Global; 31] = v.try_into().expect("T774: 31 checkpoint globals");
        Self {
            engine,
            cache: HashMap::new(),
            store,
            linker,
            globals,
            instances: HashMap::new(),
        }
    }

    /// Build the persistent linker once: all `env` imports the U3 modules
    /// need. Called only from new(); a failure here is a programming error
    /// (the definitions are static), so the caller unwraps.
    fn build_linker(engine: &Engine) -> Result<Linker<TrackingHost>, String> {
        let mut linker: Linker<TrackingHost> = Linker::new(engine);
        linker
            .func_wrap(
                "env",
                "mem_load",
                |mut caller: Caller<'_, TrackingHost>, addr: i64, size: i64| {
                    caller
                        .data_mut()
                        .ops_mut()
                        .mem_load(addr, size)
                        .map_err(|e| Error::host(HostMsg(e)))
                },
            )
            .map_err(|e| format!("link mem_load: {e}"))?;
        linker
            .func_wrap(
                "env",
                "mem_store",
                |mut caller: Caller<'_, TrackingHost>, addr: i64, size: i64, val: i64| {
                    caller
                        .data_mut()
                        .ops_mut()
                        .mem_store(addr, size, val)
                        .map_err(|e| Error::host(HostMsg(e)))
                },
            )
            .map_err(|e| format!("link mem_store: {e}"))?;
        linker
            .func_wrap("env", "wfi", |mut caller: Caller<'_, TrackingHost>| {
                caller.data_mut().wfi_seen = true;
                caller.data_mut().ops_mut().wfi();
                Ok(())
            })
            .map_err(|e| format!("link wfi: {e}"))?;
        linker
            .func_wrap(
                "env",
                "sysreg_load",
                |mut caller: Caller<'_, TrackingHost>, reg: i64, _pad: i64| {
                    let idx = u8::try_from(reg)
                        .map_err(|_| Error::host(HostMsg(format!("sysreg_load: bad index"))))?;
                    caller
                        .data_mut()
                        .ops_mut()
                        .sysreg_load(idx)
                        .map_err(|e| Error::host(HostMsg(e)))
                },
            )
            .map_err(|e| format!("link sysreg_load: {e}"))?;
        linker
            .func_wrap(
                "env",
                "sysreg_store",
                |mut caller: Caller<'_, TrackingHost>, reg: i64, val: i64| {
                    let idx = u8::try_from(reg)
                        .map_err(|_| Error::host(HostMsg(format!("sysreg_store: bad index"))))?;
                    caller
                        .data_mut()
                        .ops_mut()
                        .sysreg_store(idx, val)
                        .map_err(|e| Error::host(HostMsg(e)))
                },
            )
            .map_err(|e| format!("link sysreg_store: {e}"))?;
        linker
            .func_wrap(
                "env",
                "hvc",
                |mut caller: Caller<'_, TrackingHost>, func_id: i64, arg1: i64| {
                    caller
                        .data_mut()
                        .ops_mut()
                        .hvc(func_id, arg1)
                        .map_err(|e| Error::host(HostMsg(e)))
                },
            )
            .map_err(|e| format!("link hvc: {e}"))?;
        // Track T631: Q-register file access (same contract as wasmtime).
        linker
            .func_wrap(
                "env",
                "q_get_lo",
                |mut caller: Caller<'_, TrackingHost>, reg: i64| {
                    let idx = u8::try_from(reg)
                        .map_err(|_| Error::host(HostMsg(format!("q_get_lo: bad index"))))?;
                    caller
                        .data_mut()
                        .ops_mut()
                        .q_get_lo(idx)
                        .map_err(|e| Error::host(HostMsg(e)))
                },
            )
            .map_err(|e| format!("link q_get_lo: {e}"))?;
        linker
            .func_wrap(
                "env",
                "q_get_hi",
                |mut caller: Caller<'_, TrackingHost>, reg: i64| {
                    let idx = u8::try_from(reg)
                        .map_err(|_| Error::host(HostMsg(format!("q_get_hi: bad index"))))?;
                    caller
                        .data_mut()
                        .ops_mut()
                        .q_get_hi(idx)
                        .map_err(|e| Error::host(HostMsg(e)))
                },
            )
            .map_err(|e| format!("link q_get_hi: {e}"))?;
        linker
            .func_wrap(
                "env",
                "q_set_lo",
                |mut caller: Caller<'_, TrackingHost>, reg: i64, val: i64| {
                    let idx = u8::try_from(reg)
                        .map_err(|_| Error::host(HostMsg(format!("q_set_lo: bad index"))))?;
                    caller
                        .data_mut()
                        .ops_mut()
                        .q_set_lo(idx, val)
                        .map_err(|e| Error::host(HostMsg(e)))
                },
            )
            .map_err(|e| format!("link q_set_lo: {e}"))?;
        linker
            .func_wrap(
                "env",
                "q_set_hi",
                |mut caller: Caller<'_, TrackingHost>, reg: i64, val: i64| {
                    let idx = u8::try_from(reg)
                        .map_err(|_| Error::host(HostMsg(format!("q_set_hi: bad index"))))?;
                    caller
                        .data_mut()
                        .ops_mut()
                        .q_set_hi(idx, val)
                        .map_err(|e| Error::host(HostMsg(e)))
                },
            )
            .map_err(|e| format!("link q_set_hi: {e}"))?;
        Ok(linker)
    }

    fn compile(&mut self, wasm: &WasmModule) -> Result<Module, String> {
        if let Some(m) = self.cache.get(&wasm.bytes) {
            return Ok(m.clone());
        }
        let module =
            Module::new(&self.engine, &wasm.bytes[..]).map_err(|e| format!("module: {e}"))?;
        self.cache.insert(wasm.bytes.clone(), module.clone());
        Ok(module)
    }
}

impl Default for WasmiExecutor {
    fn default() -> Self {
        Self::new()
    }
}

/// Wraps a host-side [`HostOps`] `String` error as a wasmi host error so the
/// trap message survives the import boundary.
#[derive(Debug)]
struct HostMsg(String);

impl std::fmt::Display for HostMsg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HostMsg {}

impl HostError for HostMsg {}

/// The store data: the orchestrator's [`HostOps`] for the block execution
/// in progress, plus whether the `wfi` import fired.
///
/// T774: `ops` is an optional NonNull pointer, not a borrow, so the
/// Store can outlive a single run_block call (a `*mut dyn HostOps`
/// cannot be nulled: fat pointers are not Thin). run_block sets it
/// to the live host borrow before any import closure can run and
/// clears it to None before returning. SAFETY: the pointer is only
/// dereferenced (via [`TrackingHost::ops_mut`]) while run_block
/// holds `host` borrowed; no reference escapes the call, and the
/// pointer is None outside a call.
struct TrackingHost {
    ops: Option<std::ptr::NonNull<dyn HostOps>>,
    wfi_seen: bool,
}

impl TrackingHost {
    /// The current call's host. SAFETY: run_block sets `ops` to a live
    /// `&mut dyn HostOps` before any import closure runs, and clears it
    /// before returning; closures only run inside `run.call`.
    fn ops_mut(&mut self) -> &mut dyn HostOps {
        // SAFETY: see struct docs; ops is Some during a call.
        unsafe {
            self.ops
                .expect("T774: wasmi host pointer is null outside a call")
                .as_mut()
        }
    }
}

/// T774-hotfix #19.2: Drop guard that clears the persistent store's host
/// pointer. Created in run_block right after binding the host; dropped at
/// the end of run_block on EVERY exit path (including `?` early returns),
/// so a failed call can never leave a dangling host pointer behind.
/// Holds a raw pointer (not a borrow) so the rest of run_block can keep
/// using the store. SAFETY: the guard never outlives the run_block call
/// that created it, and the store (owned by the executor) outlives the
/// guard, so the pointer is always valid when Drop runs.
struct ClearHostOnDrop {
    store: *mut Store<TrackingHost>,
}

impl Drop for ClearHostOnDrop {
    fn drop(&mut self) {
        // SAFETY: see struct docs.
        unsafe {
            (*self.store).data_mut().ops = None;
        }
    }
}

impl BlockExecutor for WasmiExecutor {
    fn run_block(
        &mut self,
        wasm: &WasmModule,
        regs: &mut [u64; 31],
        host: &mut dyn HostOps,
    ) -> Result<(i64, bool), String> {
        let module = self.compile(wasm)?;
        // T774: re-bind the persistent store to this call's host, and
        // checkpoint the registers in through the persistent globals.
        // SAFETY: the host borrow's lifetime is erased here on purpose:
        // the pointer lives in the store only until run.call returns
        // and is cleared to None before run_block returns, so no
        // reference derived from it can outlive the call.
        let host_ptr: *mut dyn HostOps =
            unsafe { std::mem::transmute::<&mut dyn HostOps, *mut dyn HostOps>(host) };
        self.store.data_mut().ops = std::ptr::NonNull::new(host_ptr);
        self.store.data_mut().wfi_seen = false;
        // T774-hotfix #19.2: Drop guard clears the host pointer on EVERY
        // exit path (including `?` early returns below); the manual clear
        // at the end of the old body could be skipped by an error return,
        // leaving a dangling host pointer in the persistent store.
        let _clear_host = ClearHostOnDrop {
            store: &mut self.store as *mut Store<TrackingHost>,
        };
        for (i, g) in self.globals.iter().enumerate() {
            g.set(&mut self.store, Val::I64(regs[i] as i64))
                .map_err(|e| format!("set r{i}: {e}"))?;
        }

        // T774-hotfix #19.2: cache the instantiated (Instance, TypedFunc)
        // per module. instantiate_and_start on EVERY call grew the
        // persistent store without bound (each instantiation registers a
        // new instance in the store); now each distinct module instantiates
        // once. wasmi 2 folds plain `instantiate` into
        // `instantiate_and_start`; U3 modules declare no start function.
        if !self.instances.contains_key(&wasm.bytes) {
            let instance = self
                .linker
                .instantiate_and_start(&mut self.store, &module)
                .map_err(|e| format!("instantiate: {e}"))?;
            let run = instance
                .get_typed_func::<(), i64>(&self.store, "run")
                .map_err(|e| format!("export 'run': {e}"))?;
            self.instances.insert(wasm.bytes.clone(), (instance, run));
        }
        let (_, run) = self
            .instances
            .get(&wasm.bytes)
            .expect("instance just cached");
        let exit_addr = run
            .call(&mut self.store, ())
            .map_err(|e| format!("trap: {e}"))?;
        for (i, g) in self.globals.iter().enumerate() {
            if let Val::I64(v) = g.get(&self.store) {
                regs[i] = v as u64;
            }
        }
        let wfi_seen = self.store.data().wfi_seen;
        Ok((exit_addr, wfi_seen))
    }

    fn cache_len(&self) -> usize {
        self.cache.len()
    }

    fn invalidate(&mut self) {
        self.cache.clear();
        self.instances.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pathn_contracts::cpu::{BlockExit, IrBlock, IrOp, SysReg};
    use pathn_contracts::machine::SysRegs;

    /// Minimal host: a flat RAM with bounds checking. Panics are fine —
    /// these tests never trigger unexpected calls by construction.
    struct RamHost {
        ram: Vec<u8>,
        wfi_calls: u32,
        sysregs: SysRegs,
        qregs: [[u64; 2]; 32],
    }

    impl RamHost {
        fn new(size: usize) -> Self {
            Self {
                ram: vec![0; size],
                wfi_calls: 0,
                sysregs: SysRegs::default(),
                qregs: [[0; 2]; 32],
            }
        }
    }

    impl HostOps for RamHost {
        fn mem_load(&mut self, addr: i64, size: i64) -> Result<i64, String> {
            let (a, s) = (addr as usize, size as usize);
            let bytes = self
                .ram
                .get(a..a + s)
                .ok_or_else(|| format!("load OOB {addr}#{size}"))?;
            let mut val = 0i64;
            for (i, b) in bytes.iter().enumerate() {
                val |= (*b as i64) << (8 * i);
            }
            Ok(val)
        }

        fn mem_store(&mut self, addr: i64, size: i64, val: i64) -> Result<(), String> {
            let (a, s) = (addr as usize, size as usize);
            let slot = self
                .ram
                .get_mut(a..a + s)
                .ok_or_else(|| format!("store OOB {addr}#{size}"))?;
            for (i, b) in slot.iter_mut().enumerate() {
                *b = ((val >> (8 * i)) & 0xff) as u8;
            }
            Ok(())
        }

        fn wfi(&mut self) {
            self.wfi_calls += 1;
        }

        fn sysreg_load(&mut self, reg: u8) -> Result<i64, String> {
            let sel = SysRegs::from_index(reg)
                .ok_or_else(|| format!("sysreg_load: bad index {reg}"))?;
            Ok(self.sysregs.load(sel) as i64)
        }

        fn sysreg_store(&mut self, reg: u8, val: i64) -> Result<(), String> {
            let sel = SysRegs::from_index(reg)
                .ok_or_else(|| format!("sysreg_store: bad index {reg}"))?;
            self.sysregs.store(sel, val as u64);
            Ok(())
        }

        fn hvc(&mut self, func_id: i64, arg1: i64) -> Result<i64, String> {
            // Test stub mirrors the orchestrator's PSCI dispatch (T575/T579 aligned to QEMU virt oracle).
            const PSCI_VERSION: u64 = 0x8400_0000;
            const PSCI_MIGRATE_INFO_TYPE: u64 = 0x8400_0006;
            const PSCI_FEATURES: u64 = 0x8400_000a;
            match func_id as u64 {
                PSCI_VERSION => Ok(0x0001_0001),
                PSCI_MIGRATE_INFO_TYPE => Ok(2),
                PSCI_FEATURES => match arg1 as u64 {
                    0x8400_0000..=0x8400_0004
                    | 0x8400_0006
                    | 0x8400_0008
                    | 0x8400_0009
                    | 0x8400_000a
                    | 0xc400_0001
                    | 0xc400_0003
                    | 0xc400_0004
                    | 0x95c1_ba5d..=0x95c1_ba5f => Ok(0),
                    _ => Ok(-1),
                },
                _ => Ok(-1),
            }
        }

        // Track T631: the test host owns Q state, like WasmHost.
        fn q_get_lo(&mut self, reg: u8) -> Result<i64, String> {
            let q = self
                .qregs
                .get(reg as usize)
                .ok_or_else(|| format!("q_get_lo: bad Q register {reg}"))?;
            Ok(q[0] as i64)
        }
        fn q_get_hi(&mut self, reg: u8) -> Result<i64, String> {
            let q = self
                .qregs
                .get(reg as usize)
                .ok_or_else(|| format!("q_get_hi: bad Q register {reg}"))?;
            Ok(q[1] as i64)
        }
        fn q_set_lo(&mut self, reg: u8, val: i64) -> Result<(), String> {
            let q = self
                .qregs
                .get_mut(reg as usize)
                .ok_or_else(|| format!("q_set_lo: bad Q register {reg}"))?;
            q[0] = val as u64;
            Ok(())
        }
        fn q_set_hi(&mut self, reg: u8, val: i64) -> Result<(), String> {
            let q = self
                .qregs
                .get_mut(reg as usize)
                .ok_or_else(|| format!("q_set_hi: bad Q register {reg}"))?;
            q[1] = val as u64;
            Ok(())
        }
    }

    fn compile(ops: Vec<IrOp>, exits: Vec<BlockExit>) -> WasmModule {
        u3_wasm_jit::compile(&IrBlock {
            entry_addr: 0,
            ops,
            exits,
        })
    }

    #[test]
    fn backend_runs_u3_block() {
        let wasm = compile(
            vec![
                IrOp::Mov { dst: 0, imm: 42 },
                IrOp::Branch { target: 0x100 },
            ],
            vec![BlockExit::Branch(0x100)],
        );
        let mut exe = WasmiExecutor::new();
        let mut regs = [0u64; 31];
        let mut host = RamHost::new(0x1000);

        let (exit, wfi) = exe.run_block(&wasm, &mut regs, &mut host).unwrap();
        assert_eq!(exit, 0x100);
        assert!(!wfi);
        assert_eq!(regs[0], 42);
        assert_eq!(exe.cache_len(), 1);

        // Same bytes again: compile cache hit, no second compilation.
        let (exit2, wfi2) = exe.run_block(&wasm, &mut regs, &mut host).unwrap();
        assert_eq!(exit2, 0x100);
        assert!(!wfi2);
        assert_eq!(exe.cache_len(), 1);
    }

    #[test]
    fn t631_backend_loadq_storeq_roundtrip() {
        // 16 bytes at 0x100: lo then hi, little-endian.
        let mut host = RamHost::new(0x1000);
        let lo: u64 = 0x1122_3344_5566_7788;
        let hi: u64 = 0x99AA_BBCC_DDEE_FF00;
        host.ram[0x100..0x108].copy_from_slice(&lo.to_le_bytes());
        host.ram[0x108..0x110].copy_from_slice(&hi.to_le_bytes());
        let wasm = compile(
            vec![
                IrOp::Mov { dst: 0, imm: 0x100 },
                IrOp::LoadQ {
                    dst: 5,
                    base: 0,
                    off: 0,
                },
                // Fresh zero base: the store address is regs[base]+off,
                // so base 1 (= 0) with off 0x200 lands exactly at 0x200.
                IrOp::Mov { dst: 1, imm: 0 },
                IrOp::StoreQ {
                    src: 5,
                    base: 1,
                    off: 0x200,
                },
                IrOp::Branch { target: 0x100 },
            ],
            vec![BlockExit::Branch(0x100)],
        );
        let mut exe = WasmiExecutor::new();
        let mut regs = [0u64; 31];
        let (exit, wfi) = exe.run_block(&wasm, &mut regs, &mut host).unwrap();
        assert_eq!(exit, 0x100);
        assert!(!wfi);
        assert_eq!(host.qregs[5], [lo, hi]);
        assert_eq!(&host.ram[0x200..0x208], &lo.to_le_bytes());
        assert_eq!(&host.ram[0x208..0x210], &hi.to_le_bytes());

        // Out-of-range Q index traps loudly instead of touching memory.
        let bad = compile(
            vec![
                IrOp::Mov { dst: 0, imm: 0x100 },
                IrOp::LoadQ {
                    dst: 32,
                    base: 0,
                    off: 0,
                },
                IrOp::Branch { target: 0x100 },
            ],
            vec![BlockExit::Branch(0x100)],
        );
        let err = exe.run_block(&bad, &mut regs, &mut host).unwrap_err();
        assert!(
            err.contains("bad Q register"),
            "unexpected trap message: {err}"
        );
    }

    #[test]
    fn backend_umulh_values() {
        // UMULH: dst = ((n as u128 * m as u128) >> 64) as u64.
        // Verified against Rust u128 across edge cases.
        let cases: &[(u64, u64)] = &[
            (0, 0),
            (1, 1),
            (u64::MAX, 1),
            (u64::MAX, u64::MAX),
            (0xFFFFFFFFFFFFFFFF, 0xFFFFFFFFFFFFFFFF),
            (0x123456789ABCDEF0, 0xFEDCBA9876543210),
            (1 << 63, 2),
            (1 << 32, 1 << 32),
        ];
        for &(a, b) in cases {
            let wasm = compile(
                vec![
                    IrOp::Mov { dst: 0, imm: a },
                    IrOp::Mov { dst: 1, imm: b },
                    IrOp::Umulh { dst: 2, n: 0, m: 1 },
                    IrOp::Branch { target: 0x100 },
                ],
                vec![BlockExit::Branch(0x100)],
            );
            let mut exe = WasmiExecutor::new();
            let mut regs = [0u64; 31];
            let mut host = RamHost::new(0x1000);
            exe.run_block(&wasm, &mut regs, &mut host).unwrap();
            let expected = ((a as u128 * b as u128) >> 64) as u64;
            assert_eq!(regs[2], expected, "umulh({a:#x}, {b:#x})");
        }
    }

    #[test]
    fn backend_smulh_values() {
        // SMULH: dst = ((n as i128 * m as i128) >> 64) as u64 (arithmetic).
        let cases: &[(u64, u64)] = &[
            (0, 0),
            (1, 1),
            (u64::MAX, 1), // -1 * 1 = -1 -> high = all 1s
            (u64::MAX, u64::MAX), // (-1)*(-1) = 1 -> high = 0
            (1 << 63, 1 << 63), // (-2^63)*(-2^63) = 2^126 -> high = 2^62
            (0x8000000000000000, 2), // (-2^63)*2 = -2^64 -> high = -1
        ];
        for &(a, b) in cases {
            let wasm = compile(
                vec![
                    IrOp::Mov { dst: 0, imm: a },
                    IrOp::Mov { dst: 1, imm: b },
                    IrOp::Smulh { dst: 2, n: 0, m: 1 },
                    IrOp::Branch { target: 0x100 },
                ],
                vec![BlockExit::Branch(0x100)],
            );
            let mut exe = WasmiExecutor::new();
            let mut regs = [0u64; 31];
            let mut host = RamHost::new(0x1000);
            exe.run_block(&wasm, &mut regs, &mut host).unwrap();
            let expected = ((a as i64 as i128 * b as i64 as i128) >> 64) as u64;
            assert_eq!(regs[2], expected, "smulh({a:#x}, {b:#x})");
        }
    }

    #[test]
    fn backend_umull_values() {
        // UMULL: dst = (n as u32 as u64) * (m as u32 as u64).
        let cases: &[(u64, u64)] = &[
            (0, 0),
            (1, 1),
            (u32::MAX as u64, 1),
            (u32::MAX as u64, u32::MAX as u64), // max 32-bit product
            (0x1_0000_0001, 0x1_0000_0001), // upper bits ignored, low 32 bits = 1
            (0xFFFF_FFFF_FFFF_FFFF, 0xFFFF_FFFF_FFFF_FFFF), // upper bits ignored
        ];
        for &(a, b) in cases {
            let wasm = compile(
                vec![
                    IrOp::Mov { dst: 0, imm: a },
                    IrOp::Mov { dst: 1, imm: b },
                    IrOp::Umull { dst: 2, n: 0, m: 1 },
                    IrOp::Branch { target: 0x100 },
                ],
                vec![BlockExit::Branch(0x100)],
            );
            let mut exe = WasmiExecutor::new();
            let mut regs = [0u64; 31];
            let mut host = RamHost::new(0x1000);
            exe.run_block(&wasm, &mut regs, &mut host).unwrap();
            let expected = (a as u32 as u64).wrapping_mul(b as u32 as u64);
            assert_eq!(regs[2], expected, "umull({a:#x}, {b:#x})");
        }
    }

    #[test]
    fn backend_smull_values() {
        // SMULL: dst = (n as i32 as i64) * (m as i32 as i64).
        let cases: &[(u64, u64)] = &[
            (0, 0),
            (1, 1),
            (0xFFFF_FFFF, 1), // -1 * 1 = -1 (as u64)
            (0xFFFF_FFFF, 0xFFFF_FFFF), // (-1)*(-1) = 1
            (0x8000_0000, 2), // (-2^31)*2 = -2^32 (as u64)
            (0x1_FFFF_FFFF, 0x1_FFFF_FFFF), // upper bits ignored, low = -1
        ];
        for &(a, b) in cases {
            let wasm = compile(
                vec![
                    IrOp::Mov { dst: 0, imm: a },
                    IrOp::Mov { dst: 1, imm: b },
                    IrOp::Smull { dst: 2, n: 0, m: 1 },
                    IrOp::Branch { target: 0x100 },
                ],
                vec![BlockExit::Branch(0x100)],
            );
            let mut exe = WasmiExecutor::new();
            let mut regs = [0u64; 31];
            let mut host = RamHost::new(0x1000);
            exe.run_block(&wasm, &mut regs, &mut host).unwrap();
            let expected = (a as u32 as i32 as i64).wrapping_mul(b as u32 as i32 as i64) as u64;
            assert_eq!(regs[2], expected, "smull({a:#x}, {b:#x})");
        }
    }

    #[test]
    fn backend_smaddl_values() {
        // SMADDL: dst = a + (n as i32 as i64) * (m as i32 as i64).
        let cases: &[(u64, u64, u64)] = &[
            (0, 0, 0),
            (10, 3, 4),       // 10 + 3*4 = 22
            (0, 0xFFFF_FFFF, 0xFFFF_FFFF), // 0 + (-1)*(-1) = 1
            (5, 0x8000_0000, 2), // 5 + (-2^31)*2 = 5 - 2^32
            (0xFFFF_FFFF_FFFF_FFFF, 1, 1), // -1 + 1 = 0 (wrapping)
        ];
        for &(acc, n, m) in cases {
            let wasm = compile(
                vec![
                    IrOp::Mov { dst: 0, imm: n },
                    IrOp::Mov { dst: 1, imm: m },
                    IrOp::Mov { dst: 3, imm: acc },
                    IrOp::Smaddl { dst: 2, n: 0, m: 1, a: 3 },
                    IrOp::Branch { target: 0x100 },
                ],
                vec![BlockExit::Branch(0x100)],
            );
            let mut exe = WasmiExecutor::new();
            let mut regs = [0u64; 31];
            let mut host = RamHost::new(0x1000);
            exe.run_block(&wasm, &mut regs, &mut host).unwrap();
            let expected = acc.wrapping_add(
                (n as u32 as i32 as i64).wrapping_mul(m as u32 as i32 as i64) as u64
            );
            assert_eq!(regs[2], expected, "smaddl({acc:#x}, {n:#x}, {m:#x})");
        }
    }

    #[test]
    fn backend_smsubl_values() {
        // SMSUBL: dst = a - (n as i32 as i64) * (m as i32 as i64).
        let cases: &[(u64, u64, u64)] = &[
            (0, 0, 0),
            (10, 3, 4),       // 10 - 3*4 = -2 (wrapping)
            (0, 0xFFFF_FFFF, 0xFFFF_FFFF), // 0 - (-1)*(-1) = -1 (wrapping)
        ];
        for &(acc, n, m) in cases {
            let wasm = compile(
                vec![
                    IrOp::Mov { dst: 0, imm: n },
                    IrOp::Mov { dst: 1, imm: m },
                    IrOp::Mov { dst: 3, imm: acc },
                    IrOp::Smsubl { dst: 2, n: 0, m: 1, a: 3 },
                    IrOp::Branch { target: 0x100 },
                ],
                vec![BlockExit::Branch(0x100)],
            );
            let mut exe = WasmiExecutor::new();
            let mut regs = [0u64; 31];
            let mut host = RamHost::new(0x1000);
            exe.run_block(&wasm, &mut regs, &mut host).unwrap();
            let expected = acc.wrapping_sub(
                (n as u32 as i32 as i64).wrapping_mul(m as u32 as i32 as i64) as u64
            );
            assert_eq!(regs[2], expected, "smsubl({acc:#x}, {n:#x}, {m:#x})");
        }
    }

    #[test]
    fn backend_umaddl_values() {
        // UMADDL: dst = a + (n as u32 as u64) * (m as u32 as u64).
        let cases: &[(u64, u64, u64)] = &[
            (0, 0, 0),
            (10, 3, 4),       // 10 + 12 = 22
            (0, 0xFFFF_FFFF, 0xFFFF_FFFF), // (2^32-1)^2
            (1, 0xFFFF_FFFF, 2), // 1 + 2*(2^32-1)
        ];
        for &(acc, n, m) in cases {
            let wasm = compile(
                vec![
                    IrOp::Mov { dst: 0, imm: n },
                    IrOp::Mov { dst: 1, imm: m },
                    IrOp::Mov { dst: 3, imm: acc },
                    IrOp::Umaddl { dst: 2, n: 0, m: 1, a: 3 },
                    IrOp::Branch { target: 0x100 },
                ],
                vec![BlockExit::Branch(0x100)],
            );
            let mut exe = WasmiExecutor::new();
            let mut regs = [0u64; 31];
            let mut host = RamHost::new(0x1000);
            exe.run_block(&wasm, &mut regs, &mut host).unwrap();
            let expected = acc.wrapping_add(
                (n as u32 as u64).wrapping_mul(m as u32 as u64)
            );
            assert_eq!(regs[2], expected, "umaddl({acc:#x}, {n:#x}, {m:#x})");
        }
    }

    #[test]
    fn backend_umsubl_values() {
        // UMSUBL: dst = a - (n as u32 as u64) * (m as u32 as u64).
        let cases: &[(u64, u64, u64)] = &[
            (100, 3, 4),      // 100 - 12 = 88
            (0, 1, 1),         // 0 - 1 = MAX (wrapping)
        ];
        for &(acc, n, m) in cases {
            let wasm = compile(
                vec![
                    IrOp::Mov { dst: 0, imm: n },
                    IrOp::Mov { dst: 1, imm: m },
                    IrOp::Mov { dst: 3, imm: acc },
                    IrOp::Umsubl { dst: 2, n: 0, m: 1, a: 3 },
                    IrOp::Branch { target: 0x100 },
                ],
                vec![BlockExit::Branch(0x100)],
            );
            let mut exe = WasmiExecutor::new();
            let mut regs = [0u64; 31];
            let mut host = RamHost::new(0x1000);
            exe.run_block(&wasm, &mut regs, &mut host).unwrap();
            let expected = acc.wrapping_sub(
                (n as u32 as u64).wrapping_mul(m as u32 as u64)
            );
            assert_eq!(regs[2], expected, "umsubl({acc:#x}, {n:#x}, {m:#x})");
        }
    }

    #[test]
    fn backend_sysreg_roundtrip() {
        // MSR then MRS across SCTLR_EL1, TPIDR_EL1, DAIF, CNTHCTL_EL2.
        let wasm = compile(
            vec![
                IrOp::ReadSys { dst: 5, reg: SysReg::Daif },
                IrOp::Mov { dst: 1, imm: 0xdead },
                IrOp::WriteSys { src: 1, reg: SysReg::SctlrEl1 },
                IrOp::WriteSys { src: 1, reg: SysReg::TpidrEl1 },
                IrOp::WriteSys { src: 1, reg: SysReg::Daif },
                IrOp::WriteSys { src: 1, reg: SysReg::CnthctlEl2 },
                IrOp::WriteSys { src: 1, reg: SysReg::CpacrEl1 },
                IrOp::WriteSys { src: 1, reg: SysReg::MdscrEl1 },
                IrOp::WriteSys { src: 1, reg: SysReg::MairEl1 },
                IrOp::WriteSys { src: 1, reg: SysReg::TcrEl1 },
                IrOp::WriteSys { src: 1, reg: SysReg::Ttbr0El1 },
                IrOp::WriteSys { src: 1, reg: SysReg::Ttbr1El1 },
                // P3 (2026-10-03): GICv3 CPU interface + PMU + timers +
                // FP/SIMD + debug round-trip through the host sysregs.
                IrOp::WriteSys { src: 1, reg: SysReg::IccPmrEl1 },
                IrOp::WriteSys { src: 1, reg: SysReg::IccCtlrEl1 },
                IrOp::WriteSys { src: 1, reg: SysReg::IccIgrpen1El1 },
                IrOp::WriteSys { src: 1, reg: SysReg::IccSreEl1 },
                IrOp::WriteSys { src: 1, reg: SysReg::IccEoir1El1 },
                IrOp::WriteSys { src: 1, reg: SysReg::IccDirEl1 },
                IrOp::WriteSys { src: 1, reg: SysReg::PmcntEnClrEl0 },
                IrOp::WriteSys { src: 1, reg: SysReg::PmovsclrEl0 },
                IrOp::WriteSys { src: 1, reg: SysReg::PmxevtyperEl0 },
                IrOp::WriteSys { src: 1, reg: SysReg::PmxevcntrEl0 },
                IrOp::WriteSys { src: 1, reg: SysReg::PmuserenrEl0 },
                IrOp::WriteSys { src: 1, reg: SysReg::CntkctlEl1 },
                IrOp::WriteSys { src: 1, reg: SysReg::TpidrEl2 },
                IrOp::WriteSys { src: 1, reg: SysReg::Fpcr },
                IrOp::WriteSys { src: 1, reg: SysReg::Fpsr },
                IrOp::WriteSys { src: 1, reg: SysReg::OsdlrEl1 },
                // P4 (2026-10-03): debug / EL2 / GIC / misc round-trip through the host sysregs.
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgbvr0 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgbvr1 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgbvr2 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgbvr3 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgbvr4 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgbvr5 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgbvr6 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgbvr7 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgbvr8 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgbvr9 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgbvr10 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgbvr11 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgbvr12 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgbvr13 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgbvr14 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgbvr15 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgbcr0 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgbcr1 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgbcr2 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgbcr3 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgbcr4 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgbcr5 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgbcr6 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgbcr7 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgbcr8 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgbcr9 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgbcr10 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgbcr11 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgbcr12 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgbcr13 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgbcr14 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgbcr15 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgwvr0 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgwvr1 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgwvr2 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgwvr3 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgwvr4 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgwvr5 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgwvr6 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgwvr7 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgwvr8 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgwvr9 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgwvr10 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgwvr11 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgwvr12 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgwvr13 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgwvr14 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgwvr15 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgwcr0 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgwcr1 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgwcr2 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgwcr3 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgwcr4 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgwcr5 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgwcr6 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgwcr7 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgwcr8 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgwcr9 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgwcr10 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgwcr11 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgwcr12 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgwcr13 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgwcr14 },
                IrOp::WriteSys { src: 1, reg: SysReg::Dbgwcr15 },
                IrOp::WriteSys { src: 1, reg: SysReg::VpidrEl2 },
                IrOp::WriteSys { src: 1, reg: SysReg::VmpidrEl2 },
                IrOp::WriteSys { src: 1, reg: SysReg::CptrEl2 },
                IrOp::WriteSys { src: 1, reg: SysReg::MdcrEl2 },
                IrOp::WriteSys { src: 1, reg: SysReg::HstrEl2 },
                IrOp::WriteSys { src: 1, reg: SysReg::ZcrEl2 },
                IrOp::WriteSys { src: 1, reg: SysReg::VbarEl2 },
                IrOp::WriteSys { src: 1, reg: SysReg::IchHcrEl2 },
                IrOp::WriteSys { src: 1, reg: SysReg::VttbrEl2 },
                IrOp::WriteSys { src: 1, reg: SysReg::SpsrEl2 },
                IrOp::WriteSys { src: 1, reg: SysReg::ElrEl2 },
                IrOp::WriteSys { src: 1, reg: SysReg::PmscrEl2 },
                IrOp::WriteSys { src: 1, reg: SysReg::IccSreEl2 },
                IrOp::WriteSys { src: 1, reg: SysReg::IccBpr1El1 },
                IrOp::WriteSys { src: 1, reg: SysReg::IccAp0r0El1 },
                IrOp::WriteSys { src: 1, reg: SysReg::IccAp0r1El1 },
                IrOp::WriteSys { src: 1, reg: SysReg::IccAp0r2El1 },
                IrOp::WriteSys { src: 1, reg: SysReg::IccAp0r3El1 },
                IrOp::WriteSys { src: 1, reg: SysReg::IccAp1r0El1 },
                IrOp::WriteSys { src: 1, reg: SysReg::IccAp1r1El1 },
                IrOp::WriteSys { src: 1, reg: SysReg::IccAp1r2El1 },
                IrOp::WriteSys { src: 1, reg: SysReg::IccAp1r3El1 },
                IrOp::WriteSys { src: 1, reg: SysReg::IccSgi1rEl1 },
                IrOp::WriteSys { src: 1, reg: SysReg::DisrEl1 },
                IrOp::WriteSys { src: 1, reg: SysReg::LorcEl1 },
                IrOp::WriteSys { src: 1, reg: SysReg::PmccntrEl0 },
                IrOp::WriteSys { src: 1, reg: SysReg::ZcrEl1 },
                IrOp::ReadSys { dst: 2, reg: SysReg::SctlrEl1 },
                IrOp::ReadSys { dst: 3, reg: SysReg::TpidrEl1 },
                IrOp::ReadSys { dst: 4, reg: SysReg::CnthctlEl2 },
                IrOp::ReadSys { dst: 6, reg: SysReg::CpacrEl1 },
                IrOp::ReadSys { dst: 7, reg: SysReg::MdscrEl1 },
                IrOp::ReadSys { dst: 8, reg: SysReg::MairEl1 },
                IrOp::ReadSys { dst: 9, reg: SysReg::TcrEl1 },
                IrOp::ReadSys { dst: 10, reg: SysReg::Ttbr0El1 },
                IrOp::ReadSys { dst: 11, reg: SysReg::Ttbr1El1 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgbvr0 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgbvr1 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgbvr2 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgbvr3 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgbvr4 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgbvr5 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgbvr6 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgbvr7 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgbvr8 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgbvr9 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgbvr10 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgbvr11 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgbvr12 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgbvr13 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgbvr14 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgbvr15 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgbcr0 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgbcr1 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgbcr2 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgbcr3 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgbcr4 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgbcr5 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgbcr6 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgbcr7 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgbcr8 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgbcr9 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgbcr10 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgbcr11 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgbcr12 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgbcr13 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgbcr14 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgbcr15 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgwvr0 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgwvr1 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgwvr2 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgwvr3 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgwvr4 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgwvr5 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgwvr6 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgwvr7 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgwvr8 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgwvr9 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgwvr10 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgwvr11 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgwvr12 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgwvr13 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgwvr14 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgwvr15 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgwcr0 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgwcr1 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgwcr2 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgwcr3 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgwcr4 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgwcr5 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgwcr6 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgwcr7 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgwcr8 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgwcr9 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgwcr10 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgwcr11 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgwcr12 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgwcr13 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgwcr14 },
                IrOp::ReadSys { dst: 9, reg: SysReg::Dbgwcr15 },
                IrOp::ReadSys { dst: 9, reg: SysReg::VpidrEl2 },
                IrOp::ReadSys { dst: 9, reg: SysReg::VmpidrEl2 },
                IrOp::ReadSys { dst: 9, reg: SysReg::CptrEl2 },
                IrOp::ReadSys { dst: 9, reg: SysReg::MdcrEl2 },
                IrOp::ReadSys { dst: 9, reg: SysReg::HstrEl2 },
                IrOp::ReadSys { dst: 9, reg: SysReg::ZcrEl2 },
                IrOp::ReadSys { dst: 9, reg: SysReg::VbarEl2 },
                IrOp::ReadSys { dst: 9, reg: SysReg::IchHcrEl2 },
                IrOp::ReadSys { dst: 9, reg: SysReg::VttbrEl2 },
                IrOp::ReadSys { dst: 9, reg: SysReg::SpsrEl2 },
                IrOp::ReadSys { dst: 9, reg: SysReg::ElrEl2 },
                IrOp::ReadSys { dst: 9, reg: SysReg::PmscrEl2 },
                IrOp::ReadSys { dst: 9, reg: SysReg::IccSreEl2 },
                IrOp::ReadSys { dst: 9, reg: SysReg::IccBpr1El1 },
                IrOp::ReadSys { dst: 9, reg: SysReg::IccAp0r0El1 },
                IrOp::ReadSys { dst: 9, reg: SysReg::IccAp0r1El1 },
                IrOp::ReadSys { dst: 9, reg: SysReg::IccAp0r2El1 },
                IrOp::ReadSys { dst: 9, reg: SysReg::IccAp0r3El1 },
                IrOp::ReadSys { dst: 9, reg: SysReg::IccAp1r0El1 },
                IrOp::ReadSys { dst: 9, reg: SysReg::IccAp1r1El1 },
                IrOp::ReadSys { dst: 9, reg: SysReg::IccAp1r2El1 },
                IrOp::ReadSys { dst: 9, reg: SysReg::IccAp1r3El1 },
                IrOp::ReadSys { dst: 9, reg: SysReg::DisrEl1 },
                IrOp::ReadSys { dst: 9, reg: SysReg::LorcEl1 },
                IrOp::ReadSys { dst: 9, reg: SysReg::PmccntrEl0 },
                IrOp::ReadSys { dst: 9, reg: SysReg::ZcrEl1 },
                IrOp::Branch { target: 0x10 },
            ],
            vec![BlockExit::Branch(0x10)],
        );
        let mut exe = WasmiExecutor::new();
        let mut regs = [0u64; 31];
        let mut host = RamHost::new(0x1000);
        let (exit, _) = exe.run_block(&wasm, &mut regs, &mut host).unwrap();
        assert_eq!(exit, 0x10);
        // DAIF default (Linux ARM64 boot protocol) read before the store.
        assert_eq!(regs[5], 0x3c0);
        // Stored values round-trip through the host.
        assert_eq!(regs[2], 0xdead);
        assert_eq!(regs[3], 0xdead);
        assert_eq!(regs[4], 0xdead);
        assert_eq!(host.sysregs.sctlr_el1, 0xdead);
        assert_eq!(host.sysregs.tpidr_el1, 0xdead);
        assert_eq!(host.sysregs.daif, 0xdead);
        assert_eq!(host.sysregs.cnthctl_el2, 0xdead);
        // CPACR_EL1 (GB-9, host-call index 9) round-trips through the host.
        assert_eq!(regs[6], 0xdead);
        assert_eq!(host.sysregs.cpacr_el1, 0xdead);
        // MDSCR_EL1 (GB-10, host-call index 10) round-trips through the host.
        assert_eq!(regs[7], 0xdead);
        assert_eq!(host.sysregs.mdscr_el1, 0xdead);
        // MAIR_EL1 (GB-13, host-call index 11) round-trips through the host.
        assert_eq!(regs[8], 0xdead);
        assert_eq!(host.sysregs.mair_el1, 0xdead);
        // TCR_EL1 (GB-17, host-call index 12) round-trips through the host.
        assert_eq!(regs[9], 0xdead);
        assert_eq!(host.sysregs.tcr_el1, 0xdead);
        // TTBR0_EL1 (GB-18, host-call index 13) round-trips through the host.
        assert_eq!(regs[10], 0xdead);
        assert_eq!(host.sysregs.ttbr0_el1, 0xdead);
        // TTBR1_EL1 (GB-19, host-call index 14) round-trips through the host.
        assert_eq!(regs[11], 0xdead);
        assert_eq!(host.sysregs.ttbr1_el1, 0xdead);
        // P3 (host-call indices 27..=44): the new registers store and read
        // back through the same host-call path the kernel will use.
        assert_eq!(host.sysregs.icc_pmr_el1, 0xdead);
        assert_eq!(host.sysregs.icc_ctlr_el1, 0xdead);
        assert_eq!(host.sysregs.icc_igrpen1_el1, 0xdead);
        assert_eq!(host.sysregs.icc_sre_el1, 0xdead);
        assert_eq!(host.sysregs.icc_eoir1_el1, 0xdead);
        assert_eq!(host.sysregs.icc_dir_el1, 0xdead);
        assert_eq!(host.sysregs.pmcnt_enclr_el0, 0xdead);
        assert_eq!(host.sysregs.pmovsclr_el0, 0xdead);
        assert_eq!(host.sysregs.pmxevtyper_el0, 0xdead);
        assert_eq!(host.sysregs.pmxevcntr_el0, 0xdead);
        assert_eq!(host.sysregs.pmuserenr_el0, 0xdead);
        assert_eq!(host.sysregs.cntkctl_el1, 0xdead);
        assert_eq!(host.sysregs.tpidr_el2, 0xdead);
        assert_eq!(host.sysregs.fpcr, 0xdead);
        assert_eq!(host.sysregs.fpsr, 0xdead);
        assert_eq!(host.sysregs.osdlr_el1, 0xdead);
        // P4 (host-call indices 45..=135): spot-check the new registers
        // round-trip through the same host-call path the kernel will use.
        assert_eq!(host.sysregs.zcr_el1, 0xdead);
        assert_eq!(host.sysregs.icc_sre_el2, 0xdead);
        assert_eq!(host.sysregs.pmccntr_el0, 0xdead);
        assert_eq!(host.sysregs.dbg_bvr[7], 0xdead);
        assert_eq!(host.sysregs.dbg_bcr[0], 0xdead);
        assert_eq!(host.sysregs.dbg_wvr[15], 0xdead);
        assert_eq!(host.sysregs.dbg_wcr[15], 0xdead);
        assert_eq!(host.sysregs.icc_ap0r[2], 0xdead);
        assert_eq!(host.sysregs.icc_ap1r[3], 0xdead);
        assert_eq!(host.sysregs.icc_bpr1_el1, 0xdead);
        assert_eq!(host.sysregs.icc_sgi1r_el1, 0xdead);
        assert_eq!(host.sysregs.vbar_el2, 0xdead);
        assert_eq!(host.sysregs.cptr_el2, 0xdead);
        assert_eq!(host.sysregs.elr_el2, 0xdead);
        assert_eq!(host.sysregs.disr_el1, 0xdead);
        assert_eq!(host.sysregs.lorc_el1, 0xdead);
        // The last ReadSys (ZcrEl1) left 0xdead in x9.
        assert_eq!(regs[9], 0xdead);
    }

    #[test]
    fn backend_p3_tval_derives_from_cval() {
        // P3 slice D: CNTP_TVAL_EL0 is the honest CVAL alias. Pre-load the
        // host's compare, then MSR TVAL and read it back through the host
        // calls the compiled block will use.
        let mut exe = WasmiExecutor::new();
        let mut regs = [0u64; 31];
        let mut host = RamHost::new(0x1000);
        host.sysregs.cntpct_el0 = 1_000_000;
        host.sysregs.cntp_cval_el0 = 2_000_000;
        // Read TVAL: expect 1_000_000 (low 32 bits of 2M − 1M).
        let wasm = compile(
            vec![
                IrOp::ReadSys {
                    dst: 0,
                    reg: SysReg::CntpTvalEl0,
                },
                IrOp::Branch { target: 0x10 },
            ],
            vec![BlockExit::Branch(0x10)],
        );
        exe.run_block(&wasm, &mut regs, &mut host).unwrap();
        assert_eq!(regs[0], 1_000_000);
        // Write TVAL = 500_000: CVAL becomes counter + 500_000.
        let wasm = compile(
            vec![
                IrOp::Mov { dst: 1, imm: 500_000 },
                IrOp::WriteSys {
                    src: 1,
                    reg: SysReg::CntpTvalEl0,
                },
                IrOp::Branch { target: 0x10 },
            ],
            vec![BlockExit::Branch(0x10)],
        );
        exe.run_block(&wasm, &mut regs, &mut host).unwrap();
        assert_eq!(host.sysregs.cntp_cval_el0, 1_500_000);
    }

    #[test]
    fn backend_p3_gic_defaults() {
        // P3 slice A: ICC_SRE_EL1 defaults to 1 (sysreg path) and
        // ICC_PMR_EL1 to 0 (all masked) in a fresh host.
        let wasm = compile(
            vec![
                IrOp::ReadSys {
                    dst: 0,
                    reg: SysReg::IccSreEl1,
                },
                IrOp::ReadSys {
                    dst: 1,
                    reg: SysReg::IccPmrEl1,
                },
                IrOp::Branch { target: 0x10 },
            ],
            vec![BlockExit::Branch(0x10)],
        );
        let mut exe = WasmiExecutor::new();
        let mut regs = [0u64; 31];
        let mut host = RamHost::new(0x1000);
        exe.run_block(&wasm, &mut regs, &mut host).unwrap();
        assert_eq!(regs[0], 0x1);
        assert_eq!(regs[1], 0x0);
    }

    #[test]
    fn backend_daif_rmw() {
        // GB-11: MSR DAIFClr, #0x8 (measured step 7461) clears D from the
        // persistent DAIF (default 0x3c0 -> 0x1c0); a following op with
        // set=0x80, clr=0x340 then yields (0x1c0 | 0x80) & !0x340 = 0x80.
        let wasm = compile(
            vec![
                IrOp::DaifRmw { set: 0, clr: 0x200 },
                IrOp::DaifRmw { set: 0x80, clr: 0x340 },
                IrOp::Branch { target: 0x10 },
            ],
            vec![BlockExit::Branch(0x10)],
        );
        let mut exe = WasmiExecutor::new();
        let mut regs = [0u64; 31];
        let mut host = RamHost::new(0x1000);
        let (exit, _) = exe.run_block(&wasm, &mut regs, &mut host).unwrap();
        assert_eq!(exit, 0x10);
        assert_eq!(host.sysregs.daif, 0x80);
    }

    #[test]
    fn backend_traps_loudly() {
        let wasm = compile(vec![IrOp::Trap { reason: "boom" }], vec![BlockExit::ExitVm]);
        let mut exe = WasmiExecutor::new();
        let mut regs = [0u64; 31];
        let mut host = RamHost::new(0x1000);

        let err = exe.run_block(&wasm, &mut regs, &mut host).unwrap_err();
        assert!(err.contains("trap"), "expected a trap error, got: {err}");
    }

    #[test]
    fn backend_wfi_flag() {
        let wasm = compile(vec![IrOp::Wfi], vec![BlockExit::FallThrough(0x4)]);
        let mut exe = WasmiExecutor::new();
        let mut regs = [0u64; 31];
        let mut host = RamHost::new(0x1000);

        let (exit, wfi) = exe.run_block(&wasm, &mut regs, &mut host).unwrap();
        assert_eq!(exit, 0x4);
        assert!(wfi, "wfi_seen must be true after env.wfi fires");
        assert_eq!(host.wfi_calls, 1);
    }

    #[test]
    fn backend_host_mem_roundtrip() {
        // x1 = 0x200; x2 = 0xdeadbeef; store x2 -> [x1]; x3 = load [x1].
        let wasm = compile(
            vec![
                IrOp::Mov { dst: 1, imm: 0x200 },
                IrOp::Mov {
                    dst: 2,
                    imm: 0xdead_beef,
                },
                IrOp::StoreDyn {
                    src: 2,
                    base: 1,
                    off: 0,
                    size: 8,
                },
                IrOp::LoadDyn {
                    dst: 3,
                    base: 1,
                    off: 0,
                    size: 8,
                },
                IrOp::Branch { target: 0x108 },
            ],
            vec![BlockExit::Branch(0x108)],
        );
        let mut exe = WasmiExecutor::new();
        let mut regs = [0u64; 31];
        let mut host = RamHost::new(0x1000);

        let (exit, _) = exe.run_block(&wasm, &mut regs, &mut host).unwrap();
        assert_eq!(exit, 0x108);
        assert_eq!(regs[3], 0xdead_beef);

        // Confirm the bytes actually traveled through the host RAM, not a
        // hidden engine memory: read the raw host buffer directly.
        let mut raw = 0i64;
        for (i, b) in host.ram[0x200..0x208].iter().enumerate() {
            raw |= (*b as i64) << (8 * i);
        }
        assert_eq!(raw, 0xdead_beef);
    }

    #[test]
    fn invalidate_clears_cache() {
        let wasm = compile(
            vec![IrOp::Mov { dst: 0, imm: 1 }, IrOp::Branch { target: 0x4 }],
            vec![BlockExit::Branch(0x4)],
        );
        let mut exe = WasmiExecutor::new();
        let mut regs = [0u64; 31];
        let mut host = RamHost::new(0x1000);

        exe.run_block(&wasm, &mut regs, &mut host).unwrap();
        assert_eq!(exe.cache_len(), 1);
        exe.invalidate();
        assert_eq!(exe.cache_len(), 0);
    }

    /// T774 probe: time N run_block calls on a trivial module and print
    /// us/call. No strict perf assert (box load varies); the number is the
    /// measurement for the persistent-store lever (before/after). The
    /// correctness asserts (exit + regs on every call) are strict.
    #[test]
    fn t774_persistent_store_probe_timing() {
        let wasm = compile(
            vec![
                IrOp::Mov { dst: 0, imm: 42 },
                IrOp::Branch { target: 0x100 },
            ],
            vec![BlockExit::Branch(0x100)],
        );
        let mut exe = WasmiExecutor::new();
        let mut host = RamHost::new(0x1000);
        let mut regs = [0u64; 31];
        let (exit, _) = exe.run_block(&wasm, &mut regs, &mut host).unwrap();
        assert_eq!(exit, 0x100);
        assert_eq!(regs[0], 42);
        let n = 1000u32;
        let start = std::time::Instant::now();
        for _ in 0..n {
            let mut regs = [0u64; 31];
            let (exit, _) = exe.run_block(&wasm, &mut regs, &mut host).unwrap();
            assert_eq!(exit, 0x100);
            assert_eq!(regs[0], 42);
        }
        let elapsed = start.elapsed();
        eprintln!(
            "[t774-probe] run_block x{n}: {:?} total, {:.2} us/call",
            elapsed,
            elapsed.as_micros() as f64 / n as f64
        );
    }

    /// T774: the persistent store must re-bind the host on EVERY call.
    /// Two hosts with different RAM: the second call must read the SECOND
    /// host's bytes (a stuck pointer would read the first host's).
    #[test]
    fn t774_persistent_store_rebinds_host_per_call() {
        let wasm = compile(
            vec![
                IrOp::Load {
                    dst: 1,
                    addr: 0x100,
                    size: 8,
                },
                IrOp::Branch { target: 0x100 },
            ],
            vec![BlockExit::Branch(0x100)],
        );
        let mut exe = WasmiExecutor::new();
        let mut host_a = RamHost::new(0x1000);
        host_a.ram[0x100..0x108].copy_from_slice(&0xAAAA_AAAA_AAAA_AAAAu64.to_le_bytes());
        let mut host_b = RamHost::new(0x1000);
        host_b.ram[0x100..0x108].copy_from_slice(&0xBBBB_BBBB_BBBB_BBBBu64.to_le_bytes());
        let mut regs = [0u64; 31];
        let (exit, _) = exe.run_block(&wasm, &mut regs, &mut host_a).unwrap();
        assert_eq!(exit, 0x100);
        assert_eq!(regs[1], 0xAAAA_AAAA_AAAA_AAAA);
        let mut regs = [0u64; 31];
        let (exit, _) = exe.run_block(&wasm, &mut regs, &mut host_b).unwrap();
        assert_eq!(exit, 0x100);
        assert_eq!(regs[1], 0xBBBB_BBBB_BBBB_BBBB);
        // And back to host A: the pointer follows the argument, never sticks.
        let mut regs = [0u64; 31];
        let (exit, _) = exe.run_block(&wasm, &mut regs, &mut host_a).unwrap();
        assert_eq!(exit, 0x100);
        assert_eq!(regs[1], 0xAAAA_AAAA_AAAA_AAAA);
    }

    /// T774-hotfix #19.2: the (Instance, TypedFunc) cache persists across
    /// run_block calls: the same module instantiates once, a second module
    /// adds one more entry, and invalidate() drops both caches.
    #[test]
    fn t774_instance_cache_persists_across_calls() {
        let wasm = compile(
            vec![
                IrOp::Mov { dst: 0, imm: 42 },
                IrOp::Branch { target: 0x100 },
            ],
            vec![BlockExit::Branch(0x100)],
        );
        let wasm2 = compile(
            vec![
                IrOp::Mov { dst: 0, imm: 7 },
                IrOp::Branch { target: 0x200 },
            ],
            vec![BlockExit::Branch(0x200)],
        );
        let mut exe = WasmiExecutor::new();
        let mut host = RamHost::new(0x1000);
        let mut regs = [0u64; 31];
        assert_eq!(exe.instances.len(), 0);
        let (exit, _) = exe.run_block(&wasm, &mut regs, &mut host).unwrap();
        assert_eq!(exit, 0x100);
        assert_eq!(regs[0], 42);
        assert_eq!(exe.instances.len(), 1);
        // Second call, same module: no second instantiation.
        let mut regs = [0u64; 31];
        let (exit, _) = exe.run_block(&wasm, &mut regs, &mut host).unwrap();
        assert_eq!(exit, 0x100);
        assert_eq!(regs[0], 42);
        assert_eq!(exe.instances.len(), 1);
        // A different module adds exactly one instance.
        let mut regs = [0u64; 31];
        let (exit, _) = exe.run_block(&wasm2, &mut regs, &mut host).unwrap();
        assert_eq!(exit, 0x200);
        assert_eq!(regs[0], 7);
        assert_eq!(exe.instances.len(), 2);
        // Invalidate drops modules and instances together.
        exe.invalidate();
        assert_eq!(exe.instances.len(), 0);
        assert_eq!(exe.cache_len(), 0);
        // And the executor still works after invalidation (re-instantiate).
        let mut regs = [0u64; 31];
        let (exit, _) = exe.run_block(&wasm, &mut regs, &mut host).unwrap();
        assert_eq!(exit, 0x100);
        assert_eq!(regs[0], 42);
        assert_eq!(exe.instances.len(), 1);
    }

    /// T774-hotfix #19.2: a trapping call must still release the host
    /// pointer (the old manual clear was skipped by `?` early returns).
    /// After a trap with host A, a call with host B must read B's RAM.
    #[test]
    fn t774_failed_call_releases_host_pointer() {
        let bad = compile(
            vec![
                IrOp::Mov { dst: 0, imm: 0x100 },
                IrOp::LoadQ {
                    dst: 32,
                    base: 0,
                    off: 0,
                },
                IrOp::Branch { target: 0x100 },
            ],
            vec![BlockExit::Branch(0x100)],
        );
        let good = compile(
            vec![
                IrOp::Load {
                    dst: 1,
                    addr: 0x100,
                    size: 8,
                },
                IrOp::Branch { target: 0x100 },
            ],
            vec![BlockExit::Branch(0x100)],
        );
        let mut exe = WasmiExecutor::new();
        let mut host_a = RamHost::new(0x1000);
        let mut host_b = RamHost::new(0x1000);
        host_b.ram[0x100..0x108].copy_from_slice(&0xCCCC_CCCC_CCCC_CCCCu64.to_le_bytes());
        let mut regs = [0u64; 31];
        let err = exe.run_block(&bad, &mut regs, &mut host_a).unwrap_err();
        assert!(err.contains("bad Q register"), "unexpected trap: {err}");
        // The guard must have cleared host A: this call must see host B.
        let mut regs = [0u64; 31];
        let (exit, _) = exe.run_block(&good, &mut regs, &mut host_b).unwrap();
        assert_eq!(exit, 0x100);
        assert_eq!(regs[1], 0xCCCC_CCCC_CCCC_CCCC);
    }
}
