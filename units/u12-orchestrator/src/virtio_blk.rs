//! T781 — virtio-blk over virtio-mmio (OASIS Virtio 1.2, §4.2 MMIO + §5.2
//! block device). One queue, version-2 MMIO register map, synchronous
//! completion on QueueNotify.
//!
//! Layout: three devices at QEMU `virt` slots 8/9/10, above the GPU window
//! (0x0A000000..0x0A001000, `GPU_SIZE` 0x1000) so they never collide with
//! the byte-load GPU port:
//!
//! | slot | MMIO base   | SPI | GIC ID | image    |
//! |------|-------------|-----|--------|----------|
//! | 8    | 0x0A001000  | 24  | 56     | system   |
//! | 9    | 0x0A001200  | 25  | 57     | vendor   |
//! | 10   | 0x0A001400  | 26  | 58     | userdata |
//!
//! GIC ID = 32 + SPI; SPI = 16 + slot (QEMU `virt` convention: slot *i*
//! uses SPI 16+*i*; the existing DTB node virtio_mmio@a000000 is SPI 16,
//! GIC 48, which matches the engine's dormant `VIRTIO_GPU_IRQ`).
//!
//! Offered features: `VIRTIO_F_VERSION_1` only, plus `VIRTIO_BLK_F_RO` on
//! read-only devices. No `EVENT_IDX`, no `INDIRECT_DESC` — the guest
//! therefore uses direct descriptor chains and expects an interrupt per
//! completed batch.
//!
//! Two defects in the pre-existing virtio path are corrected here (see
//! t781/transport-decision.md D1–D3):
//! - D1: `u6`'s `MMIO_QUEUE_NOTIFY = 0x044` contradicts the spec —
//!   QueueNotify is at **0x050**. This module defines the register map
//!   from the OASIS spec and does not reuse the wrong constant.
//! - D2: `u6::pop_chain` works in RAM-slice-offset coordinates, so a real
//!   guest's descriptor addresses (guest-PAs) fail its bounds checks.
//!   This module walks chains itself with PA−RAM_BASE translation.
//! - D3 (in lib.rs): `highest_pending_gic_irq` ignored SPIs; the block
//!   IRQ is raised through the extended selector.
//!
//! Backing store: host file natively, in-memory buffer on wasm32 (the
//! same device code; `File` is cfg'd out on wasm32).

use crate::{RAM_BASE, RAM_SIZE};

/// First virtio-mmio slot usable for block devices (slots 0–7 lie inside
/// the GPU window).
pub const BLK_FIRST_SLOT: u32 = 8;
/// Last virtio-mmio slot usable for block devices.
pub const BLK_LAST_SLOT: u32 = 10;
/// Size of one virtio-mmio window (matches the DTB `reg` size).
pub const MMIO_SIZE: u64 = 0x200;

/// MMIO base of a virtio slot (QEMU `virt`: slot *i* at 0x0A000000+i*0x200).
pub fn slot_base(slot: u32) -> u64 {
    0x0A00_0000 + (slot as u64) * 0x200
}

/// GIC interrupt ID of a virtio slot (SPI 16+slot → GIC ID 32+16+slot).
pub fn slot_irq(slot: u32) -> u32 {
    48 + slot
}

/// MMIO window covering all block slots (T783). The guest kernel probes
/// every DTB-declared virtio-mmio node, so an in-tree DTB that declares
/// slots 8-10 makes the kernel probe them even when no --blk device is
/// attached. Unattached slots must read as 0 (T770 GPU-window precedent)
/// instead of trapping the boot.
pub fn blk_mmio_window() -> (u64, u64) {
    let base = slot_base(BLK_FIRST_SLOT);
    (base, base + ((BLK_LAST_SLOT - BLK_FIRST_SLOT + 1) as u64) * MMIO_SIZE)
}

// OASIS Virtio 1.2 §4.2.2 — virtio-MMIO register offsets (version 2).
pub const MMIO_MAGIC: u64 = 0x000;
pub const MMIO_VERSION: u64 = 0x004;
pub const MMIO_DEVICE_ID: u64 = 0x008;
pub const MMIO_VENDOR_ID: u64 = 0x00c;
pub const MMIO_DEVICE_FEATURES: u64 = 0x010;
pub const MMIO_DEVICE_FEATURES_SEL: u64 = 0x014;
pub const MMIO_DRIVER_FEATURES: u64 = 0x020;
pub const MMIO_DRIVER_FEATURES_SEL: u64 = 0x024;
pub const MMIO_QUEUE_SEL: u64 = 0x030;
pub const MMIO_QUEUE_NUM_MAX: u64 = 0x034;
pub const MMIO_QUEUE_NUM: u64 = 0x038;
pub const MMIO_QUEUE_READY: u64 = 0x044; // D4: spec 0x044 (0x03c is legacy QueueAlign)
/// D1: the spec value. (`u6::MMIO_QUEUE_NOTIFY` says 0x044 — wrong.)
pub const MMIO_QUEUE_NOTIFY: u64 = 0x050;
pub const MMIO_INTERRUPT_STATUS: u64 = 0x060;
pub const MMIO_INTERRUPT_ACK: u64 = 0x064;
pub const MMIO_STATUS: u64 = 0x070;
pub const MMIO_QUEUE_DESC_LO: u64 = 0x080;
pub const MMIO_QUEUE_DESC_HI: u64 = 0x084;
pub const MMIO_QUEUE_AVAIL_LO: u64 = 0x090;
pub const MMIO_QUEUE_AVAIL_HI: u64 = 0x094;
pub const MMIO_QUEUE_USED_LO: u64 = 0x0a0;
pub const MMIO_QUEUE_USED_HI: u64 = 0x0a4;
pub const MMIO_CONFIG_GENERATION: u64 = 0x0fc;
pub const MMIO_DEVICE_CONFIG: u64 = 0x100;
/// Capacity high word (config + 4).
pub const MMIO_DEVICE_CONFIG_HI: u64 = 0x104;

pub const MAGIC_VALUE: u32 = 0x7472_6976; // "virt", little-endian
pub const MMIO_VERSION_VALUE: u32 = 2;
pub const VIRTIO_BLK_DEVICE_ID: u32 = 2;
pub const VENDOR_ID_VALUE: u32 = 0x1AF4;

/// Feature bits offered (OASIS §5.2.3 + §2.1).
pub const VIRTIO_F_VERSION_1: u64 = 1 << 32;
pub const VIRTIO_BLK_F_RO: u64 = 1 << 5;

/// Maximum queue size (matches `u6::VIRTQ_MAX_SIZE` for the GPU path).
pub const VIRTQ_NUM_MAX: u16 = 128;

/// Device status bits (OASIS §2.1).
pub const STATUS_ACKNOWLEDGE: u8 = 1;
pub const STATUS_DRIVER: u8 = 2;
pub const STATUS_DRIVER_OK: u8 = 4;
pub const STATUS_FEATURES_OK: u8 = 8;

/// virtio-blk request types (OASIS §5.2.5).
pub const BLK_T_IN: u32 = 0;
pub const BLK_T_OUT: u32 = 1;
pub const BLK_T_FLUSH: u32 = 4;

/// virtio-blk status codes (OASIS §5.2.5).
pub const BLK_S_OK: u8 = 0;
pub const BLK_S_IOERR: u8 = 1;
pub const BLK_S_UNSUPP: u8 = 2;

/// `struct virtio_blk_outhdr` is 16 bytes: type(u32) reserved(u32)
/// sector(u64).
pub const BLK_OUT_HDR_LEN: usize = 16;

/// Sector size in bytes.
pub const SECTOR_SIZE: u64 = 512;

/// Descriptor flags (OASIS §2.6.5).
pub const VRING_DESC_F_NEXT: u16 = 0x0001;
pub const VRING_DESC_F_WRITE: u16 = 0x0002;
pub const VRING_DESC_F_INDIRECT: u16 = 0x0004;

// ---------------------------------------------------------------------------
// Backing store
// ---------------------------------------------------------------------------

/// Backing store for one block device. `File` exists only on native
/// targets; wasm32 uses the in-memory variant (there is no host FS).
pub enum BlkBackend {
    Mem(Vec<u8>),
    #[cfg(not(target_arch = "wasm32"))]
    File(std::fs::File),
}

impl BlkBackend {
    pub fn len_bytes(&self) -> u64 {
        match self {
            BlkBackend::Mem(v) => v.len() as u64,
            #[cfg(not(target_arch = "wasm32"))]
            BlkBackend::File(f) => f.metadata().map(|m| m.len()).unwrap_or(0),
        }
    }

    fn read_at(&self, buf: &mut [u8], off: u64) -> std::io::Result<()> {
        match self {
            BlkBackend::Mem(v) => {
                let o = off as usize;
                let end = o.checked_add(buf.len()).ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::InvalidInput, "read past end")
                })?;
                if end > v.len() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "read past end of image",
                    ));
                }
                buf.copy_from_slice(&v[o..end]);
                Ok(())
            }
            #[cfg(not(target_arch = "wasm32"))]
            BlkBackend::File(f) => {
                use std::os::unix::fs::FileExt;
                f.read_exact_at(buf, off)
            }
        }
    }

    fn write_at(&mut self, buf: &[u8], off: u64) -> std::io::Result<()> {
        match self {
            BlkBackend::Mem(v) => {
                let o = off as usize;
                let end = o.checked_add(buf.len()).ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::InvalidInput, "write past end")
                })?;
                if end > v.len() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "write past end of image",
                    ));
                }
                v[o..end].copy_from_slice(buf);
                Ok(())
            }
            #[cfg(not(target_arch = "wasm32"))]
            BlkBackend::File(f) => {
                use std::os::unix::fs::FileExt;
                f.write_all_at(buf, off)
            }
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            BlkBackend::Mem(_) => Ok(()),
            #[cfg(not(target_arch = "wasm32"))]
            BlkBackend::File(f) => f.sync_all(),
        }
    }
}

impl std::fmt::Debug for BlkBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BlkBackend::Mem(v) => write!(f, "Mem({} bytes)", v.len()),
            #[cfg(not(target_arch = "wasm32"))]
            BlkBackend::File(_) => write!(f, "File(..)"),
        }
    }
}

// ---------------------------------------------------------------------------
// Snapshot-serializable device state (no backend — backends are
// runtime-only and are re-attached live at load time; see
// `restore_full_in_place`).
// ---------------------------------------------------------------------------

/// Plain device state, snapshot-serializable as a fixed 77-byte record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtioBlkState {
    pub base: u64,
    pub irq_id: u32,
    pub capacity_sectors: u64,
    pub read_only: bool,
    pub status: u8,
    pub feat_sel: u32,
    pub drv_feat_sel: u32,
    pub driver_features: u64,
    pub queue_sel: u32,
    pub queue_num: u16,
    pub queue_ready: bool,
    pub desc_addr: u64,
    pub avail_addr: u64,
    pub used_addr: u64,
    pub last_avail: u16,
    pub last_used: u16,
    pub int_status: u32,
}

/// Fixed record size: 8+4+8+1+1+4+4+8+4+2+1+8+8+8+2+2+4 = 77.
pub const BLK_STATE_RECORD_BYTES: usize = 77;

impl VirtioBlkState {
    pub fn to_bytes(&self) -> [u8; BLK_STATE_RECORD_BYTES] {
        let mut out = [0u8; BLK_STATE_RECORD_BYTES];
        let mut p = 0usize;
        out[p..p + 8].copy_from_slice(&self.base.to_le_bytes());
        p += 8;
        out[p..p + 4].copy_from_slice(&self.irq_id.to_le_bytes());
        p += 4;
        out[p..p + 8].copy_from_slice(&self.capacity_sectors.to_le_bytes());
        p += 8;
        out[p] = self.read_only as u8;
        p += 1;
        out[p] = self.status;
        p += 1;
        out[p..p + 4].copy_from_slice(&self.feat_sel.to_le_bytes());
        p += 4;
        out[p..p + 4].copy_from_slice(&self.drv_feat_sel.to_le_bytes());
        p += 4;
        out[p..p + 8].copy_from_slice(&self.driver_features.to_le_bytes());
        p += 8;
        out[p..p + 4].copy_from_slice(&self.queue_sel.to_le_bytes());
        p += 4;
        out[p..p + 2].copy_from_slice(&self.queue_num.to_le_bytes());
        p += 2;
        out[p] = self.queue_ready as u8;
        p += 1;
        out[p..p + 8].copy_from_slice(&self.desc_addr.to_le_bytes());
        p += 8;
        out[p..p + 8].copy_from_slice(&self.avail_addr.to_le_bytes());
        p += 8;
        out[p..p + 8].copy_from_slice(&self.used_addr.to_le_bytes());
        p += 8;
        out[p..p + 2].copy_from_slice(&self.last_avail.to_le_bytes());
        p += 2;
        out[p..p + 2].copy_from_slice(&self.last_used.to_le_bytes());
        p += 2;
        out[p..p + 4].copy_from_slice(&self.int_status.to_le_bytes());
        p += 4;
        debug_assert_eq!(p, BLK_STATE_RECORD_BYTES);
        out
    }

    pub fn from_bytes(b: &[u8]) -> Option<Self> {
        if b.len() != BLK_STATE_RECORD_BYTES {
            return None;
        }
        let mut p = 0usize;
        let base = u64::from_le_bytes(b[p..p + 8].try_into().ok()?);
        p += 8;
        let irq_id = u32::from_le_bytes(b[p..p + 4].try_into().ok()?);
        p += 4;
        let capacity_sectors = u64::from_le_bytes(b[p..p + 8].try_into().ok()?);
        p += 8;
        let read_only = b[p] != 0;
        p += 1;
        let status = b[p];
        p += 1;
        let feat_sel = u32::from_le_bytes(b[p..p + 4].try_into().ok()?);
        p += 4;
        let drv_feat_sel = u32::from_le_bytes(b[p..p + 4].try_into().ok()?);
        p += 4;
        let driver_features = u64::from_le_bytes(b[p..p + 8].try_into().ok()?);
        p += 8;
        let queue_sel = u32::from_le_bytes(b[p..p + 4].try_into().ok()?);
        p += 4;
        let queue_num = u16::from_le_bytes(b[p..p + 2].try_into().ok()?);
        p += 2;
        let queue_ready = b[p] != 0;
        p += 1;
        let desc_addr = u64::from_le_bytes(b[p..p + 8].try_into().ok()?);
        p += 8;
        let avail_addr = u64::from_le_bytes(b[p..p + 8].try_into().ok()?);
        p += 8;
        let used_addr = u64::from_le_bytes(b[p..p + 8].try_into().ok()?);
        p += 8;
        let last_avail = u16::from_le_bytes(b[p..p + 2].try_into().ok()?);
        p += 2;
        let last_used = u16::from_le_bytes(b[p..p + 2].try_into().ok()?);
        p += 2;
        let int_status = u32::from_le_bytes(b[p..p + 4].try_into().ok()?);
        p += 4;
        debug_assert_eq!(p, BLK_STATE_RECORD_BYTES);
        Some(Self {
            base,
            irq_id,
            capacity_sectors,
            read_only,
            status,
            feat_sel,
            drv_feat_sel,
            driver_features,
            queue_sel,
            queue_num,
            queue_ready,
            desc_addr,
            avail_addr,
            used_addr,
            last_avail,
            last_used,
            int_status,
        })
    }
}

// ---------------------------------------------------------------------------
// Device
// ---------------------------------------------------------------------------

/// One virtio-blk device on a virtio-mmio window.
#[derive(Debug)]
pub struct VirtioBlk {
    pub base: u64,
    pub irq_id: u32,
    pub backend: BlkBackend,
    pub capacity_sectors: u64,
    pub read_only: bool,
    pub status: u8,
    pub feat_sel: u32,
    pub drv_feat_sel: u32,
    pub driver_features: u64,
    pub queue_sel: u32,
    pub queue_num: u16,
    pub queue_ready: bool,
    pub desc_addr: u64,
    pub avail_addr: u64,
    pub used_addr: u64,
    pub last_avail: u16,
    pub last_used: u16,
    pub int_status: u32,
}

impl VirtioBlk {
    pub fn new(base: u64, irq_id: u32, backend: BlkBackend, read_only: bool) -> Self {
        let capacity_sectors = backend.len_bytes() / SECTOR_SIZE;
        Self {
            base,
            irq_id,
            backend,
            capacity_sectors,
            read_only,
            status: 0,
            feat_sel: 0,
            drv_feat_sel: 0,
            driver_features: 0,
            queue_sel: 0,
            queue_num: 0,
            queue_ready: false,
            desc_addr: 0,
            avail_addr: 0,
            used_addr: 0,
            last_avail: 0,
            last_used: 0,
            int_status: 0,
        }
    }

    /// In-memory-backed device (wasm32 bench path).
    pub fn new_mem(base: u64, irq_id: u32, data: Vec<u8>, read_only: bool) -> Self {
        Self::new(base, irq_id, BlkBackend::Mem(data), read_only)
    }

    /// File-backed device (native `run_kernel --blk` path).
    /// `slot` must be 8..=10; `path` is opened read-only when `ro` is set.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open_file(slot: u32, path: &str, ro: bool) -> std::io::Result<Self> {
        if !(BLK_FIRST_SLOT..=BLK_LAST_SLOT).contains(&slot) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("virtio-blk slot {slot} out of range {BLK_FIRST_SLOT}..={BLK_LAST_SLOT}"),
            ));
        }
        let file = if ro {
            std::fs::File::open(path)?
        } else {
            std::fs::OpenOptions::new().read(true).write(true).open(path)?
        };
        Ok(Self::new(slot_base(slot), slot_irq(slot), BlkBackend::File(file), ro))
    }

    /// Feature set offered to the driver.
    pub fn offered_features(&self) -> u64 {
        VIRTIO_F_VERSION_1 | if self.read_only { VIRTIO_BLK_F_RO } else { 0 }
    }

    pub fn state(&self) -> VirtioBlkState {
        VirtioBlkState {
            base: self.base,
            irq_id: self.irq_id,
            capacity_sectors: self.capacity_sectors,
            read_only: self.read_only,
            status: self.status,
            feat_sel: self.feat_sel,
            drv_feat_sel: self.drv_feat_sel,
            driver_features: self.driver_features,
            queue_sel: self.queue_sel,
            queue_num: self.queue_num,
            queue_ready: self.queue_ready,
            desc_addr: self.desc_addr,
            avail_addr: self.avail_addr,
            used_addr: self.used_addr,
            last_avail: self.last_avail,
            last_used: self.last_used,
            int_status: self.int_status,
        }
    }

    /// Apply snapshot-restored state to a live device (same base).
    /// The backend is untouched — it is the live one, not the saved one.
    pub fn apply_state(&mut self, s: &VirtioBlkState) {
        debug_assert_eq!(self.base, s.base);
        self.status = s.status;
        self.feat_sel = s.feat_sel;
        self.drv_feat_sel = s.drv_feat_sel;
        self.driver_features = s.driver_features;
        self.queue_sel = s.queue_sel;
        self.queue_num = s.queue_num;
        self.queue_ready = s.queue_ready;
        self.desc_addr = s.desc_addr;
        self.avail_addr = s.avail_addr;
        self.used_addr = s.used_addr;
        self.last_avail = s.last_avail;
        self.last_used = s.last_used;
        self.int_status = s.int_status;
    }

    fn reset(&mut self, irq_pending: &mut u64) {
        self.status = 0;
        self.feat_sel = 0;
        self.drv_feat_sel = 0;
        self.driver_features = 0;
        self.queue_sel = 0;
        self.queue_num = 0;
        self.queue_ready = false;
        self.desc_addr = 0;
        self.avail_addr = 0;
        self.used_addr = 0;
        self.last_avail = 0;
        self.last_used = 0;
        self.int_status = 0;
        *irq_pending &= !(1u64 << self.irq_id);
    }

    /// Read one MMIO register. `off` is the offset within this device's
    /// 0x200 window; `size` is the access width (1/2/4/8). Mirrors the
    /// console/GIC handlers: a u32 is computed at the aligned word, then
    /// shifted/masked to the access width.
    pub fn mmio_load(&self, off: u64, size: i64) -> Result<i64, String> {
        if !matches!(size, 1 | 2 | 4 | 8) {
            return Err(format!("virtio-blk load: bad size {size}"));
        }
        let aligned = off & !3;
        let word: u32 = match aligned {
            MMIO_MAGIC => MAGIC_VALUE,
            MMIO_VERSION => MMIO_VERSION_VALUE,
            MMIO_DEVICE_ID => VIRTIO_BLK_DEVICE_ID,
            MMIO_VENDOR_ID => VENDOR_ID_VALUE,
            MMIO_DEVICE_FEATURES => {
                let feats = self.offered_features();
                match self.feat_sel {
                    0 => feats as u32,
                    1 => (feats >> 32) as u32,
                    _ => 0,
                }
            }
            MMIO_DRIVER_FEATURES => match self.drv_feat_sel {
                0 => self.driver_features as u32,
                1 => (self.driver_features >> 32) as u32,
                _ => 0,
            },
            MMIO_QUEUE_NUM_MAX => VIRTQ_NUM_MAX as u32,
            MMIO_QUEUE_NUM => self.queue_num as u32,
            MMIO_QUEUE_READY => self.queue_ready as u32,
            MMIO_INTERRUPT_STATUS => self.int_status,
            MMIO_STATUS => self.status as u32,
            MMIO_QUEUE_DESC_LO => self.desc_addr as u32,
            MMIO_QUEUE_DESC_HI => (self.desc_addr >> 32) as u32,
            MMIO_QUEUE_AVAIL_LO => self.avail_addr as u32,
            MMIO_QUEUE_AVAIL_HI => (self.avail_addr >> 32) as u32,
            MMIO_QUEUE_USED_LO => self.used_addr as u32,
            MMIO_QUEUE_USED_HI => (self.used_addr >> 32) as u32,
            MMIO_CONFIG_GENERATION => 0,
            MMIO_DEVICE_CONFIG => (self.capacity_sectors & 0xffff_ffff) as u32,
            MMIO_DEVICE_CONFIG_HI => (self.capacity_sectors >> 32) as u32,
            _ => 0,
        };
        // 8-byte config read of capacity (virtio_cread u64 at 0x100).
        if size == 8 && aligned == MMIO_DEVICE_CONFIG {
            return Ok(self.capacity_sectors as i64);
        }
        let shift = ((off & 3) * 8) as u32;
        let ret = match size {
            1 => ((word >> shift) & 0xff) as i64,
            2 => ((word >> shift) & 0xffff) as i64,
            4 => word as i64,
            8 => word as i64,
            _ => unreachable!(),
        };
        if Self::trace_on() {
            eprintln!("[blk-mmio] base={:#x} load off={:#x} size={} -> {:#x}",
                self.base, off, size, ret);
        }
        Ok(ret)
    }

    /// Write one MMIO register. `ram` is the guest RAM slice (offsets are
    /// guest-PA − RAM_BASE); `irq_pending` is the machine's pending-IRQ
    /// bitmask (bit `irq_id` is set on completion, cleared on INT_ACK and
    /// on device reset). QueueNotify processes the queue synchronously.
    pub fn mmio_store(
        &mut self,
        off: u64,
        size: i64,
        val: i64,
        ram: &mut [u8],
        irq_pending: &mut u64,
    ) -> Result<(), String> {
        if !matches!(size, 1 | 2 | 4 | 8) {
            return Err(format!("virtio-blk store: bad size {size}"));
        }
        if Self::trace_on() {
            eprintln!("[blk-mmio] base={:#x} store off={:#x} size={} val={:#x}",
                self.base, off, size, val);
        }
        let v = val as u32;
        let aligned = off & !3;
        match aligned {
            MMIO_DEVICE_FEATURES_SEL => self.feat_sel = v,
            MMIO_DRIVER_FEATURES => {
                match self.drv_feat_sel {
                    0 => {
                        self.driver_features =
                            (self.driver_features & 0xffff_ffff_0000_0000) | v as u64
                    }
                    1 => {
                        self.driver_features =
                            (self.driver_features & 0xffff_ffff) | ((v as u64) << 32)
                    }
                    _ => {}
                }
            }
            MMIO_DRIVER_FEATURES_SEL => self.drv_feat_sel = v,
            MMIO_QUEUE_SEL => self.queue_sel = v,
            MMIO_QUEUE_NUM => self.queue_num = (v as u16).min(VIRTQ_NUM_MAX),
            MMIO_QUEUE_READY => self.queue_ready = v != 0,
            MMIO_QUEUE_NOTIFY => {
                if v == 0 {
                    if let Err(e) = self.process_queue(ram, irq_pending) {
                        eprintln!("[blk-pq-err] base={:#x} {e}", self.base);
                        return Err(e);
                    }
                }
            }
            MMIO_INTERRUPT_ACK => {
                self.int_status &= !v;
                if self.int_status == 0 {
                    *irq_pending &= !(1u64 << self.irq_id);
                }
            }
            MMIO_STATUS => {
                self.status = v as u8;
                if v == 0 {
                    self.reset(irq_pending);
                }
            }
            MMIO_QUEUE_DESC_LO => {
                self.desc_addr = (self.desc_addr & 0xffff_ffff_0000_0000) | v as u64
            }
            MMIO_QUEUE_DESC_HI => {
                self.desc_addr = (self.desc_addr & 0xffff_ffff) | ((v as u64) << 32)
            }
            MMIO_QUEUE_AVAIL_LO => {
                self.avail_addr = (self.avail_addr & 0xffff_ffff_0000_0000) | v as u64
            }
            MMIO_QUEUE_AVAIL_HI => {
                self.avail_addr = (self.avail_addr & 0xffff_ffff) | ((v as u64) << 32)
            }
            MMIO_QUEUE_USED_LO => {
                self.used_addr = (self.used_addr & 0xffff_ffff_0000_0000) | v as u64
            }
            MMIO_QUEUE_USED_HI => {
                self.used_addr = (self.used_addr & 0xffff_ffff) | ((v as u64) << 32)
            }
            _ => {}
        }
        Ok(())
    }

    // -- guest-RAM helpers (offsets are guest-PA − RAM_BASE) ---------------

    fn pa_off(pa: u64) -> Option<usize> {
        if pa < RAM_BASE || pa >= RAM_BASE + RAM_SIZE {
            return None;
        }
        Some((pa - RAM_BASE) as usize)
    }

    fn read_u16(ram: &[u8], pa: u64) -> Result<u16, String> {
        let o = Self::pa_off(pa).ok_or_else(|| format!("blk: PA {pa:#x} outside RAM"))?;
        ram.get(o..o + 2)
            .ok_or_else(|| "blk: ring read out of range".to_string())
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
    }

    fn read_u32(ram: &[u8], pa: u64) -> Result<u32, String> {
        let o = Self::pa_off(pa).ok_or_else(|| format!("blk: PA {pa:#x} outside RAM"))?;
        ram.get(o..o + 4)
            .ok_or_else(|| "blk: ring read out of range".to_string())
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_u64(ram: &[u8], pa: u64) -> Result<u64, String> {
        let o = Self::pa_off(pa).ok_or_else(|| format!("blk: PA {pa:#x} outside RAM"))?;
        ram.get(o..o + 8)
            .ok_or_else(|| "blk: ring read out of range".to_string())
            .map(|b| u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
    }

    fn write_u16(ram: &mut [u8], pa: u64, v: u16) -> Result<(), String> {
        let o = Self::pa_off(pa).ok_or_else(|| format!("blk: PA {pa:#x} outside RAM"))?;
        let dst = ram
            .get_mut(o..o + 2)
            .ok_or_else(|| "blk: ring write out of range".to_string())?;
        dst.copy_from_slice(&v.to_le_bytes());
        Ok(())
    }

    fn write_u32(ram: &mut [u8], pa: u64, v: u32) -> Result<(), String> {
        let o = Self::pa_off(pa).ok_or_else(|| format!("blk: PA {pa:#x} outside RAM"))?;
        let dst = ram
            .get_mut(o..o + 4)
            .ok_or_else(|| "blk: ring write out of range".to_string())?;
        dst.copy_from_slice(&v.to_le_bytes());
        Ok(())
    }

    /// True when the Step 2 smoke-probe trace env var is set.
    fn trace_on() -> bool {
        std::env::var_os("T781_BLK_TRACE").is_some()
    }

    /// CRC32 (IEEE, table-less bit-by-bit — data here is small) over
    /// bytes already transferred, for the Step 2 smoke-probe trace.
    fn crc32_ieee(data: &[u8], mut crc: u32) -> u32 {
        crc = !crc;
        for &byte in data {
            crc ^= byte as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
            }
        }
        !crc
    }

    /// Process every available descriptor chain on queue 0, synchronously.
    /// Structural malformation (bad head, loop, indirect descriptor,
    /// out-of-range ring) is a hard error — fail loudly, never silently
    /// succeed. Data errors (short image, write to a read-only device)
    /// complete the request with an error status byte instead.
    pub fn process_queue(&mut self, ram: &mut [u8], irq_pending: &mut u64) -> Result<(), String> {
        // Step 2 smoke-probe trace: one line per completed request.
        let trace = std::env::var_os("T781_BLK_TRACE").is_some();
        if !self.queue_ready || self.status & STATUS_DRIVER_OK == 0 {
            return Ok(());
        }
        if self.queue_num == 0 || self.desc_addr == 0 || self.avail_addr == 0 || self.used_addr == 0
        {
            return Ok(());
        }
        if trace {
            let avail_now = Self::read_u16(ram, self.avail_addr + 2).unwrap_or(0xffff);
            eprintln!(
                "[blk-pq] base={:#x} avail_idx={} last_avail={} qsz={} desc={:#x} avail={:#x} used={:#x}",
                self.base, avail_now, self.last_avail, self.queue_num,
                self.desc_addr, self.avail_addr, self.used_addr
            );
        }
        let qsz = self.queue_num;
        let mut completed: u32 = 0;
        loop {
            let avail_idx = Self::read_u16(ram, self.avail_addr + 2)?;
            if avail_idx == self.last_avail {
                break;
            }
            let slot = (self.last_avail % qsz) as u64;
            let head = Self::read_u16(ram, self.avail_addr + 4 + slot * 2)?;
            if head >= qsz {
                return Err(format!("blk: avail head {head} >= queue size {qsz}"));
            }
            // Walk the chain (direct descriptors only — INDIRECT_DESC is
            // never offered, so a guest that sets it is malformed here).
            let mut segs: Vec<(u64, u32, u16)> = Vec::new();
            let mut visited = [false; 128];
            let mut idx = head;
            loop {
                if idx >= qsz {
                    return Err(format!("blk: chain index {idx} >= queue size {qsz}"));
                }
                if visited[idx as usize] {
                    return Err("blk: descriptor loop detected".to_string());
                }
                if segs.len() >= qsz as usize {
                    return Err("blk: chain longer than queue size".to_string());
                }
                visited[idx as usize] = true;
                let dpa = self.desc_addr + (idx as u64) * 16;
                let addr = Self::read_u64(ram, dpa)?;
                let len = Self::read_u32(ram, dpa + 8)?;
                let flags = Self::read_u16(ram, dpa + 12)?;
                let next = Self::read_u16(ram, dpa + 14)?;
                if flags & VRING_DESC_F_INDIRECT != 0 {
                    return Err("blk: indirect descriptor not supported".to_string());
                }
                segs.push((addr, len, flags));
                if flags & VRING_DESC_F_NEXT == 0 {
                    break;
                }
                idx = next;
            }
            if segs.len() < 2 {
                return Err(format!("blk: chain has {} segments, need >= 2", segs.len()));
            }
            // Header: first segment, readable, >= 16 bytes.
            let (haddr, hlen, hflags) = segs[0];
            if hflags & VRING_DESC_F_WRITE != 0 || hlen < BLK_OUT_HDR_LEN as u32 {
                return Err("blk: bad request header segment".to_string());
            }
            let hoff = Self::pa_off(haddr).ok_or_else(|| "blk: header PA outside RAM".to_string())?;
            let hdr = ram
                .get(hoff..hoff + BLK_OUT_HDR_LEN)
                .ok_or_else(|| "blk: header read out of range".to_string())?;
            let req_type = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
            let sector = u64::from_le_bytes([
                hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
            ]);
            // Status: last segment, writable, >= 1 byte.
            let (saddr, slen, sflags) = segs[segs.len() - 1];
            if sflags & VRING_DESC_F_WRITE == 0 || slen < 1 {
                return Err("blk: bad status segment".to_string());
            }
            let data_segs = &segs[1..segs.len() - 1];
            let total: u64 = data_segs.iter().map(|s| s.1 as u64).sum();
            let mut status = BLK_S_OK;
            let mut written: u32 = 0;
            let mut read_crc: u32 = 0;
            match req_type {
                BLK_T_IN => {
                    if total % SECTOR_SIZE != 0 {
                        status = BLK_S_IOERR;
                    } else if sector.checked_mul(SECTOR_SIZE).map_or(true, |b| {
                        b.checked_add(total).map_or(true, |e| e > self.capacity_sectors * SECTOR_SIZE)
                    }) {
                        status = BLK_S_IOERR;
                    } else {
                        let mut off = sector * SECTOR_SIZE;
                        for &(addr, len, flags) in data_segs {
                            if flags & VRING_DESC_F_WRITE == 0 {
                                status = BLK_S_IOERR;
                                break;
                            }
                            let o = match Self::pa_off(addr) {
                                Some(o) => o,
                                None => {
                                    status = BLK_S_IOERR;
                                    break;
                                }
                            };
                            let dst = match ram.get_mut(o..o + len as usize) {
                                Some(d) => d,
                                None => {
                                    status = BLK_S_IOERR;
                                    break;
                                }
                            };
                            if self.backend.read_at(dst, off).is_err() {
                                status = BLK_S_IOERR;
                                break;
                            }
                            if trace {
                                read_crc = Self::crc32_ieee(dst, read_crc);
                            }
                            off += len as u64;
                        }
                        if status == BLK_S_OK {
                            written = total as u32;
                        }
                    }
                }
                BLK_T_OUT => {
                    if self.read_only {
                        status = BLK_S_IOERR;
                    } else if total % SECTOR_SIZE != 0 {
                        status = BLK_S_IOERR;
                    } else if sector.checked_mul(SECTOR_SIZE).map_or(true, |b| {
                        b.checked_add(total).map_or(true, |e| e > self.capacity_sectors * SECTOR_SIZE)
                    }) {
                        status = BLK_S_IOERR;
                    } else {
                        let mut off = sector * SECTOR_SIZE;
                        for &(addr, len, flags) in data_segs {
                            if flags & VRING_DESC_F_WRITE != 0 {
                                status = BLK_S_IOERR;
                                break;
                            }
                            let o = match Self::pa_off(addr) {
                                Some(o) => o,
                                None => {
                                    status = BLK_S_IOERR;
                                    break;
                                }
                            };
                            let src = match ram.get(o..o + len as usize) {
                                Some(d) => d,
                                None => {
                                    status = BLK_S_IOERR;
                                    break;
                                }
                            };
                            if self.backend.write_at(src, off).is_err() {
                                status = BLK_S_IOERR;
                                break;
                            }
                            off += len as u64;
                        }
                        if status == BLK_S_OK {
                            written = total as u32;
                        }
                    }
                }
                BLK_T_FLUSH => {
                    if !data_segs.is_empty() {
                        status = BLK_S_IOERR;
                    } else if self.backend.flush().is_err() {
                        status = BLK_S_IOERR;
                    }
                }
                _ => status = BLK_S_UNSUPP,
            }
            if trace {
                eprintln!(
                    "[blk-trace] base={:#x} type={} sector={} bytes={} crc32={:08x} status={}",
                    self.base, req_type, sector, total, read_crc, status
                );
            }
            // Write the status byte, then commit to the used ring.
            let soff = Self::pa_off(saddr).ok_or_else(|| "blk: status PA outside RAM".to_string())?;
            if let Some(dst) = ram.get_mut(soff..soff + 1) {
                dst[0] = status;
            } else {
                return Err("blk: status write out of range".to_string());
            }
            let uslot = (self.last_used % qsz) as u64;
            Self::write_u32(ram, self.used_addr + 4 + uslot * 8, head as u32)?;
            Self::write_u32(ram, self.used_addr + 4 + uslot * 8 + 4, written)?;
            self.last_used = self.last_used.wrapping_add(1);
            Self::write_u16(ram, self.used_addr + 2, self.last_used)?;
            self.last_avail = self.last_avail.wrapping_add(1);
            completed += 1;
        }
        if completed > 0 {
            self.int_status |= 1;
            *irq_pending |= 1u64 << self.irq_id;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const R: u64 = RAM_BASE;

    fn test_dev(ro: bool) -> (VirtioBlk, Vec<u8>) {
        // 8-sector (4 KiB) image: sector i filled with byte i.
        let mut img = vec![0u8; 8 * 512];
        for (i, s) in img.chunks_mut(512).enumerate() {
            s.fill(i as u8);
        }
        let dev = VirtioBlk::new(slot_base(8), slot_irq(8), BlkBackend::Mem(img), ro);
        // 1 MiB of guest RAM for rings/descriptors/buffers.
        (dev, vec![0u8; 1 << 20])
    }

    /// Program the queue the way the Linux driver does (status, features,
    /// queue addresses, ready, DRIVER_OK), then kick.
    fn program(dev: &mut VirtioBlk, ram: &mut [u8], desc: u64, avail: u64, used: u64) {
        let mut pend: u64 = 0;
        dev.mmio_store(MMIO_STATUS, 4, 1, ram, &mut pend).unwrap();
        dev.mmio_store(MMIO_STATUS, 4, 3, ram, &mut pend).unwrap();
        // Read features page 0 and 1, write them back as driver features.
        let f0 = dev.mmio_load(MMIO_DEVICE_FEATURES, 4).unwrap();
        dev.mmio_store(MMIO_DRIVER_FEATURES, 4, f0, ram, &mut pend).unwrap();
        dev.mmio_store(MMIO_DEVICE_FEATURES_SEL, 4, 1, ram, &mut pend).unwrap();
        dev.mmio_store(MMIO_DRIVER_FEATURES_SEL, 4, 1, ram, &mut pend).unwrap();
        let f1 = dev.mmio_load(MMIO_DEVICE_FEATURES, 4).unwrap();
        dev.mmio_store(MMIO_DRIVER_FEATURES, 4, f1, ram, &mut pend).unwrap();
        dev.mmio_store(MMIO_DEVICE_FEATURES_SEL, 4, 0, ram, &mut pend).unwrap();
        dev.mmio_store(MMIO_DRIVER_FEATURES_SEL, 4, 0, ram, &mut pend).unwrap();
        dev.mmio_store(MMIO_STATUS, 4, 8 | 3, ram, &mut pend).unwrap();
        assert_eq!(dev.status, 8 | 3);
        dev.mmio_store(MMIO_QUEUE_SEL, 4, 0, ram, &mut pend).unwrap();
        assert_eq!(dev.mmio_load(MMIO_QUEUE_NUM_MAX, 4).unwrap(), 128);
        dev.mmio_store(MMIO_QUEUE_NUM, 4, 128, ram, &mut pend).unwrap();
        let mut w = |dev: &mut VirtioBlk, lo: u64, hi: u64, pa: u64| {
            dev.mmio_store(lo, 4, pa as u32 as i64, ram, &mut pend).unwrap();
            dev.mmio_store(hi, 4, (pa >> 32) as u32 as i64, ram, &mut pend).unwrap();
        };
        w(dev, MMIO_QUEUE_DESC_LO, MMIO_QUEUE_DESC_HI, desc);
        w(dev, MMIO_QUEUE_AVAIL_LO, MMIO_QUEUE_AVAIL_HI, avail);
        w(dev, MMIO_QUEUE_USED_LO, MMIO_QUEUE_USED_HI, used);
        dev.mmio_store(MMIO_QUEUE_READY, 4, 1, ram, &mut pend).unwrap();
        dev.mmio_store(MMIO_STATUS, 4, 8 | 3 | 4, ram, &mut pend).unwrap();
        assert_eq!(dev.status & STATUS_DRIVER_OK, STATUS_DRIVER_OK);
    }

    fn wr16(ram: &mut [u8], pa: u64, v: u16) {
        let o = (pa - R) as usize;
        ram[o..o + 2].copy_from_slice(&v.to_le_bytes());
    }
    fn wr32(ram: &mut [u8], pa: u64, v: u32) {
        let o = (pa - R) as usize;
        ram[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn wr64(ram: &mut [u8], pa: u64, v: u64) {
        let o = (pa - R) as usize;
        ram[o..o + 8].copy_from_slice(&v.to_le_bytes());
    }
    fn rd16(ram: &[u8], pa: u64) -> u16 {
        let o = (pa - R) as usize;
        u16::from_le_bytes([ram[o], ram[o + 1]])
    }
    fn rd32(ram: &[u8], pa: u64) -> u32 {
        let o = (pa - R) as usize;
        u32::from_le_bytes([ram[o], ram[o + 1], ram[o + 2], ram[o + 3]])
    }

    /// Build one chain: header(type, sector) + data buffer + status byte.
    /// Returns the head descriptor index (0).
    fn build_chain(ram: &mut [u8], desc: u64, avail: u64, req_type: u32, sector: u64,
                   data_pa: u64, data_len: u32, data_write: bool) {
        // desc 0: header (readable)
        let hdr_pa = R + 0x8000;
        wr32(ram, hdr_pa, req_type);
        wr32(ram, hdr_pa + 4, 0);
        wr64(ram, hdr_pa + 8, sector);
        wr64(ram, desc, hdr_pa);
        wr32(ram, desc + 8, 16);
        wr16(ram, desc + 12, VRING_DESC_F_NEXT);
        wr16(ram, desc + 14, 1);
        // desc 1: data
        wr64(ram, desc + 16, data_pa);
        wr32(ram, desc + 24, data_len);
        let mut fl = VRING_DESC_F_NEXT;
        if data_write { fl |= VRING_DESC_F_WRITE; }
        wr16(ram, desc + 28, fl);
        wr16(ram, desc + 30, 2);
        // desc 2: status (writable)
        let st_pa = R + 0x9000;
        wr64(ram, desc + 32, st_pa);
        wr32(ram, desc + 40, 1);
        wr16(ram, desc + 44, VRING_DESC_F_WRITE);
        wr16(ram, desc + 46, 0);
        // avail ring: idx=1, ring[0]=0
        wr16(ram, avail + 2, 1);
        wr16(ram, avail + 4, 0);
    }

    #[test]
    fn t781_mmio_register_map() {
        let (dev, _ram) = test_dev(false);
        assert_eq!(dev.mmio_load(MMIO_MAGIC, 4).unwrap(), MAGIC_VALUE as i64);
        assert_eq!(dev.mmio_load(MMIO_VERSION, 4).unwrap(), 2);
        assert_eq!(dev.mmio_load(MMIO_DEVICE_ID, 4).unwrap(), 2);
        assert_eq!(dev.mmio_load(MMIO_VENDOR_ID, 4).unwrap(), 0x1af4);
        assert_eq!(dev.mmio_load(MMIO_QUEUE_NUM_MAX, 4).unwrap(), 128);
        // Capacity: 8 sectors.
        assert_eq!(dev.mmio_load(MMIO_DEVICE_CONFIG, 8).unwrap(), 8);
        assert_eq!(dev.mmio_load(MMIO_DEVICE_CONFIG, 4).unwrap(), 8);
        assert_eq!(dev.mmio_load(MMIO_DEVICE_CONFIG + 4, 4).unwrap(), 0);
        // Features: page 0 has no bit 32; page 1 has bit 0 (VERSION_1).
        assert_eq!(dev.mmio_load(MMIO_DEVICE_FEATURES, 4).unwrap(), 0);
        let mut dev = dev;
        let mut ram = vec![0u8; 1 << 12];
        let mut pend: u64 = 0;
        dev.mmio_store(MMIO_DEVICE_FEATURES_SEL, 4, 1, &mut ram, &mut pend).unwrap();
        assert_eq!(dev.mmio_load(MMIO_DEVICE_FEATURES, 4).unwrap(), 1);
        // Read-only device offers BLK_F_RO (bit 5) on page 0.
        let (ro, _) = test_dev(true);
        assert_eq!(ro.mmio_load(MMIO_DEVICE_FEATURES, 4).unwrap(), 1 << 5);
    }

    #[test]
    fn t781_queue_notify_is_spec_offset() {
        // D1: the notify register is 0x050, not u6's 0x044.
        assert_eq!(MMIO_QUEUE_NOTIFY, 0x050);
        assert_ne!(MMIO_QUEUE_NOTIFY, 0x044);
    }

    #[test]
    fn t781_read_request_completes() {
        let (mut dev, mut ram) = test_dev(false);
        let desc = R + 0x1000;
        let avail = R + 0x2000;
        let used = R + 0x3000;
        program(&mut dev, &mut ram, desc, avail, used);
        // Read sector 3 (filled with byte 3) into buffer at R+0x4000.
        build_chain(&mut ram, desc, avail, BLK_T_IN, 3, R + 0x4000, 512, true);
        let mut pend: u64 = 0;
        dev.mmio_store(MMIO_QUEUE_NOTIFY, 4, 0, &mut ram, &mut pend).unwrap();
        assert_eq!(ram[0x4000..0x4000 + 512], vec![3u8; 512][..]);
        assert_eq!(ram[0x9000], BLK_S_OK);
        assert_eq!(rd16(&ram, used + 2), 1); // used.idx
        assert_eq!(rd32(&ram, used + 4), 0); // used[0].id
        assert_eq!(rd32(&ram, used + 8), 512); // used[0].len
        assert_eq!(dev.int_status, 1);
        assert_ne!(pend & (1u64 << dev.irq_id), 0);
        // INT_ACK clears the line.
        dev.mmio_store(MMIO_INTERRUPT_ACK, 4, 1, &mut ram, &mut pend).unwrap();
        assert_eq!(dev.int_status, 0);
        assert_eq!(pend & (1u64 << dev.irq_id), 0);
    }

    #[test]
    fn t781_write_request_roundtrips() {
        let (mut dev, mut ram) = test_dev(false);
        let desc = R + 0x1000;
        let avail = R + 0x2000;
        let used = R + 0x3000;
        program(&mut dev, &mut ram, desc, avail, used);
        // Write 0xAB pattern to sector 5, then read it back.
        ram[0x4000..0x4000 + 512].fill(0xAB);
        build_chain(&mut ram, desc, avail, BLK_T_OUT, 5, R + 0x4000, 512, false);
        let mut pend: u64 = 0;
        dev.mmio_store(MMIO_QUEUE_NOTIFY, 4, 0, &mut ram, &mut pend).unwrap();
        assert_eq!(ram[0x9000], BLK_S_OK);
        // Read it back into a clean buffer.
        ram[0x4000..0x4000 + 512].fill(0);
        wr16(&mut ram, avail + 2, 2); // avail.idx = 2 (second chain)
        build_chain(&mut ram, desc, avail, BLK_T_IN, 5, R + 0x4000, 512, true);
        wr16(&mut ram, avail + 2, 2);
        dev.mmio_store(MMIO_QUEUE_NOTIFY, 4, 0, &mut ram, &mut pend).unwrap();
        assert_eq!(ram[0x4000..0x4000 + 512], vec![0xAB; 512][..]);
        assert_eq!(ram[0x9000], BLK_S_OK);
    }

    #[test]
    fn t781_write_to_readonly_completes_with_ioerr() {
        let (mut dev, mut ram) = test_dev(true);
        let desc = R + 0x1000;
        let avail = R + 0x2000;
        let used = R + 0x3000;
        program(&mut dev, &mut ram, desc, avail, used);
        build_chain(&mut ram, desc, avail, BLK_T_OUT, 0, R + 0x4000, 512, false);
        let mut pend: u64 = 0;
        dev.mmio_store(MMIO_QUEUE_NOTIFY, 4, 0, &mut ram, &mut pend).unwrap();
        assert_eq!(ram[0x9000], BLK_S_IOERR);
        assert_eq!(rd16(&ram, used + 2), 1);
    }

    #[test]
    fn t781_flush_request_completes() {
        let (mut dev, mut ram) = test_dev(false);
        let desc = R + 0x1000;
        let avail = R + 0x2000;
        let used = R + 0x3000;
        program(&mut dev, &mut ram, desc, avail, used);
        // Flush: header + status only (no data segment).
        let hdr_pa = R + 0x8000;
        wr32(&mut ram, hdr_pa, BLK_T_FLUSH);
        wr32(&mut ram, hdr_pa + 4, 0);
        wr64(&mut ram, hdr_pa + 8, 0);
        wr64(&mut ram, desc, hdr_pa);
        wr32(&mut ram, desc + 8, 16);
        wr16(&mut ram, desc + 12, VRING_DESC_F_NEXT);
        wr16(&mut ram, desc + 14, 1);
        wr64(&mut ram, desc + 16, R + 0x9000);
        wr32(&mut ram, desc + 24, 1);
        wr16(&mut ram, desc + 28, VRING_DESC_F_WRITE);
        wr16(&mut ram, desc + 30, 0);
        wr16(&mut ram, avail + 2, 1);
        wr16(&mut ram, avail + 4, 0);
        let mut pend: u64 = 0;
        dev.mmio_store(MMIO_QUEUE_NOTIFY, 4, 0, &mut ram, &mut pend).unwrap();
        assert_eq!(ram[0x9000], BLK_S_OK);
        assert_eq!(rd16(&ram, used + 2), 1);
    }

    #[test]
    fn t781_state_record_roundtrips() {
        let (mut dev, mut ram) = test_dev(false);
        program(&mut dev, &mut ram, R + 0x1000, R + 0x2000, R + 0x3000);
        let st = dev.state();
        let bytes = st.to_bytes();
        assert_eq!(bytes.len(), BLK_STATE_RECORD_BYTES);
        let back = VirtioBlkState::from_bytes(&bytes).unwrap();
        assert_eq!(st, back);
        let mut dev2 = VirtioBlk::new(dev.base, dev.irq_id, BlkBackend::Mem(vec![0u8; 4096]), false);
        dev2.apply_state(&st);
        assert_eq!(dev2.state(), st);
    }
}
