// Copyright 2022-2023 Linaro Ltd. All Rights Reserved.
//          Viresh Kumar <viresh.kumar@linaro.org>
//
// SPDX-License-Identifier: Apache-2.0

use std::fs::OpenOptions;
use std::sync::Arc;

use crate::vhost_user_frontend::VhostUserDevice;
use crate::vhost_user_frontend::{GuestRegion, GuestRegionCollection};
use vhost::vhost_user::message::{VHOST_USER_CONFIG_OFFSET, VhostUserProtocolFeatures};
use virtio_bindings::virtio_config::{VIRTIO_F_ACCESS_PLATFORM, VIRTIO_F_VERSION_1};
use virtio_bindings::virtio_mmio::{
    VIRTIO_MMIO_CONFIG_GENERATION, VIRTIO_MMIO_DEVICE_FEATURES, VIRTIO_MMIO_DEVICE_FEATURES_SEL,
    VIRTIO_MMIO_DEVICE_ID, VIRTIO_MMIO_DRIVER_FEATURES, VIRTIO_MMIO_DRIVER_FEATURES_SEL,
    VIRTIO_MMIO_INT_VRING, VIRTIO_MMIO_INTERRUPT_ACK, VIRTIO_MMIO_INTERRUPT_STATUS,
    VIRTIO_MMIO_MAGIC_VALUE, VIRTIO_MMIO_QUEUE_AVAIL_HIGH, VIRTIO_MMIO_QUEUE_AVAIL_LOW,
    VIRTIO_MMIO_QUEUE_DESC_HIGH, VIRTIO_MMIO_QUEUE_DESC_LOW, VIRTIO_MMIO_QUEUE_NOTIFY,
    VIRTIO_MMIO_QUEUE_NUM, VIRTIO_MMIO_QUEUE_NUM_MAX, VIRTIO_MMIO_QUEUE_READY,
    VIRTIO_MMIO_QUEUE_SEL, VIRTIO_MMIO_QUEUE_USED_HIGH, VIRTIO_MMIO_QUEUE_USED_LOW,
    VIRTIO_MMIO_SHM_BASE_HIGH, VIRTIO_MMIO_SHM_BASE_LOW, VIRTIO_MMIO_SHM_LEN_HIGH,
    VIRTIO_MMIO_SHM_LEN_LOW, VIRTIO_MMIO_SHM_SEL, VIRTIO_MMIO_STATUS, VIRTIO_MMIO_VENDOR_ID,
    VIRTIO_MMIO_VERSION,
};
use virtio_bindings::virtio_ring::{__virtio16, vring_avail, vring_used, vring_used_elem};
use virtio_queue::desc::RawDescriptor;
use virtio_queue::{Queue, QueueT};
use vm_memory::{ByteValued, GuestMemoryAtomic};
use vm_memory::{
    GuestAddress, GuestMemoryRegion, MmapRange, MmapRegion, MmapXenFlags, guest_memory::FileOffset,
};

use vmm_sys_util::eventfd::{EFD_NONBLOCK, EventFd};

use super::{Error, Result, device::XenDevice, guest::XenGuest};
use xen_bindings::bindings::{IOREQ_READ, IOREQ_WRITE, XC_PAGE_SHIFT, XC_PAGE_SIZE, ioreq};
use xen_ioctls::xc_domain_info;

const XEN_GRANT_ADDR_OFF: u64 = 1 << 63;

fn get_dom_size(domid: u16) -> Result<usize> {
    let info = xc_domain_info(domid, 1);

    if info.len() != 1 {
        Err(Error::InvalidDomainInfo(info.len(), domid, 0))
    } else if info[0].domid != domid {
        Err(Error::InvalidDomainInfo(
            info.len(),
            domid,
            info[0].domid as usize,
        ))
    } else {
        Ok((info[0].nr_pages as usize - 4) << XC_PAGE_SHIFT)
    }
}

struct VirtQueue {
    ready: u32,
    size: u32,
    size_max: u32,
    desc_lo: u32,
    desc_hi: u32,
    avail_lo: u32,
    avail_hi: u32,
    used_lo: u32,
    used_hi: u32,

    // Guest to device
    kick: EventFd,
}

pub struct XenMmio {
    addr: u64,
    magic: [u8; 4],
    version: u8,
    vendor_id: u32,
    status: u32,
    queue_sel: u32,
    device_features_sel: u32,
    driver_features: u64,
    driver_features_sel: u32,
    interrupt_state: u32,
    queues_count: usize,
    queues: Vec<(usize, Queue, EventFd)>,
    vq: Vec<VirtQueue>,
    regions: Vec<GuestRegion>,
    guest_size: usize,
    pool_base_lo: u32,
    pool_base_hi: u32,
    pool_len_lo: u32,
    pool_len_hi: u32,
    pool_registered: bool,
}

const VIRTIO_MMIO_POOL_BASE_LOW: u32 = 0x0d0;
const VIRTIO_MMIO_POOL_BASE_HIGH: u32 = 0x0d4;
const VIRTIO_MMIO_POOL_LEN_LOW: u32 = 0x0d8;
const VIRTIO_MMIO_POOL_LEN_HIGH: u32 = 0x0dc;
const VIRTIO_GPU_F_QUBES_PAYLOAD_POOL: u64 = 27; // Not upstream

impl XenMmio {
    pub fn new(gdev: &VhostUserDevice, guest: Arc<XenGuest>, addr: u64) -> Result<Self> {
        let sizes = gdev.queue_max_sizes();
        let guest_size = get_dom_size(guest.fe_domid)?;

        let mut mmio = Self {
            addr,
            magic: [b'v', b'i', b'r', b't'],
            version: 2,
            vendor_id: 0x4d564b4c,
            status: 0,
            queue_sel: 0,
            device_features_sel: 0,
            driver_features: 0,
            driver_features_sel: 0,
            interrupt_state: 0,
            queues_count: sizes.len(),
            queues: Vec::with_capacity(sizes.len()),
            vq: Vec::new(),
            regions: Vec::new(),
            guest_size,
            pool_base_lo: 0,
            pool_base_hi: 0,
            pool_len_lo: 0,
            pool_len_hi: 0,
            pool_registered: false,
        };

        let xfm = guest.xfm.lock().unwrap();
        let ioreq = xfm.ioreq(0)?;
        let xec = guest.xec.lock().unwrap();
        let xdm = guest.xdm.lock().unwrap();

        for (index, size) in sizes.iter().enumerate() {
            let kick = EventFd::new(EFD_NONBLOCK)?;

            if let Err(e) = xdm.set_ioeventfd(&kick, ioreq, xec.ports(), addr, index as u32, true) {
                // Roll back already-registered queues.
                for (done, vq) in mmio.vq.iter().enumerate() {
                    if let Err(e) =
                        xdm.set_ioeventfd(&vq.kick, ioreq, xec.ports(), addr, done as u32, false)
                    {
                        log::error!("failed to roll back ioeventfd {done}: {e}");
                    }
                }
                return Err(e);
            }

            mmio.vq.push(VirtQueue {
                ready: 0,
                size: 0,
                size_max: *size as u32,
                desc_lo: 0,
                desc_hi: 0,
                avail_lo: 0,
                avail_hi: 0,
                used_lo: 0,
                used_hi: 0,
                kick,
            });
        }

        Ok(mmio)
    }

    pub fn clone_kicks(&self) -> Vec<EventFd> {
        self.vq
            .iter()
            .map(|vq| vq.kick.try_clone().expect("clone kick eventfd"))
            .collect()
    }

    // Caller must not hold the mmio lock (lock order: xec -> xfm -> mmio).
    pub fn clear_ioeventfds(guest: &XenGuest, addr: u64, kicks: &[EventFd]) -> Result<()> {
        if kicks.is_empty() {
            return Ok(());
        }

        let xfm = guest.xfm.lock().unwrap();
        let ioreq = xfm.ioreq(0)?;
        let xec = guest.xec.lock().unwrap();
        let xdm = guest.xdm.lock().unwrap();

        for (index, kick) in kicks.iter().enumerate() {
            xdm.set_ioeventfd(kick, ioreq, xec.ports(), addr, index as u32, false)?;
        }

        Ok(())
    }

    fn config_read(
        &self,
        ioreq: &mut ioreq,
        gdev: &mut VhostUserDevice,
        offset: u64,
    ) -> Result<()> {
        let mut data: u64 = 0;
        let len = (ioreq.size as usize).min(8);
        gdev.read_config(offset, &mut data.as_mut_slice()[0..len]);
        ioreq.data = data;

        Ok(())
    }

    fn config_write(
        &self,
        ioreq: &mut ioreq,
        gdev: &mut VhostUserDevice,
        offset: u64,
    ) -> Result<()> {
        let len = (ioreq.size as usize).min(8);
        gdev.write_config(offset, &ioreq.data.to_ne_bytes()[0..len]);
        Ok(())
    }

    fn io_read(&self, ioreq: &mut ioreq, dev: &XenDevice, offset: u64) -> Result<()> {
        let vq = self
            .vq
            .get(self.queue_sel as usize)
            .ok_or(Error::InvalidMmioAddr("queue_sel", self.queue_sel as u64))?;
        let gdev = dev.gdev.lock().unwrap();

        ioreq.data = match offset as u32 {
            VIRTIO_MMIO_MAGIC_VALUE => u32::from_le_bytes(self.magic),
            VIRTIO_MMIO_VERSION => self.version as u32,
            VIRTIO_MMIO_DEVICE_ID => gdev.device_type(),
            VIRTIO_MMIO_VENDOR_ID => self.vendor_id,
            VIRTIO_MMIO_STATUS => self.status,
            VIRTIO_MMIO_INTERRUPT_STATUS => self.interrupt_state | VIRTIO_MMIO_INT_VRING,
            VIRTIO_MMIO_QUEUE_NUM_MAX => vq.size_max,
            VIRTIO_MMIO_DEVICE_FEATURES => {
                if self.device_features_sel > 1 {
                    return Err(Error::InvalidFeatureSel(self.device_features_sel));
                }

                let mut features = gdev.device_features();
                features |= 1 << VIRTIO_F_VERSION_1;
                features |= 1 << VIRTIO_F_ACCESS_PLATFORM;
                features |= 1 << VIRTIO_GPU_F_QUBES_PAYLOAD_POOL; // Not upstream

                (features >> (32 * self.device_features_sel)) as u32
            }
            VIRTIO_MMIO_QUEUE_READY => vq.ready,
            VIRTIO_MMIO_QUEUE_DESC_LOW => vq.desc_lo,
            VIRTIO_MMIO_QUEUE_DESC_HIGH => vq.desc_hi,
            VIRTIO_MMIO_QUEUE_USED_LOW => vq.used_lo,
            VIRTIO_MMIO_QUEUE_USED_HIGH => vq.used_hi,
            VIRTIO_MMIO_QUEUE_AVAIL_LOW => vq.avail_lo,
            VIRTIO_MMIO_QUEUE_AVAIL_HIGH => vq.avail_hi,
            VIRTIO_MMIO_CONFIG_GENERATION => {
                // TODO
                0
            }
            VIRTIO_MMIO_SHM_LEN_HIGH => !0,
            VIRTIO_MMIO_SHM_LEN_LOW => !0,
            VIRTIO_MMIO_SHM_BASE_HIGH => !0,
            VIRTIO_MMIO_SHM_BASE_LOW => !0,
            VIRTIO_MMIO_POOL_BASE_LOW => self.pool_base_lo,
            VIRTIO_MMIO_POOL_BASE_HIGH => self.pool_base_hi,
            VIRTIO_MMIO_POOL_LEN_LOW => self.pool_len_lo,
            VIRTIO_MMIO_POOL_LEN_HIGH => self.pool_len_hi,

            _ => return Err(Error::InvalidMmioAddr("read", offset)),
        } as u64;

        Ok(())
    }

    fn io_write(&mut self, ioreq: &ioreq, dev: &XenDevice, offset: u64) -> Result<()> {
        if offset as u32 == VIRTIO_MMIO_QUEUE_SEL && (ioreq.data as usize) >= self.queues_count {
            return Err(Error::InvalidMmioAddr("queue_sel", ioreq.data));
        }

        let vq = self
            .vq
            .get_mut(self.queue_sel as usize)
            .ok_or(Error::InvalidMmioAddr("queue_sel", self.queue_sel as u64))?;

        match offset as u32 {
            VIRTIO_MMIO_DEVICE_FEATURES_SEL => {
                if (ioreq.data as u32) > 1 {
                    return Err(Error::InvalidFeatureSel(ioreq.data as u32));
                }
                self.device_features_sel = ioreq.data as u32;
            }
            VIRTIO_MMIO_DRIVER_FEATURES_SEL => {
                if (ioreq.data as u32) > 1 {
                    return Err(Error::InvalidFeatureSel(ioreq.data as u32));
                }
                self.driver_features_sel = ioreq.data as u32;
            }
            VIRTIO_MMIO_QUEUE_SEL => self.queue_sel = ioreq.data as u32,
            VIRTIO_MMIO_STATUS => self.status = ioreq.data as u32,
            VIRTIO_MMIO_QUEUE_NUM => vq.size = ioreq.data as u32,
            VIRTIO_MMIO_QUEUE_DESC_LOW => vq.desc_lo = ioreq.data as u32,
            VIRTIO_MMIO_QUEUE_DESC_HIGH => vq.desc_hi = ioreq.data as u32,
            VIRTIO_MMIO_QUEUE_USED_LOW => vq.used_lo = ioreq.data as u32,
            VIRTIO_MMIO_QUEUE_USED_HIGH => vq.used_hi = ioreq.data as u32,
            VIRTIO_MMIO_QUEUE_AVAIL_LOW => vq.avail_lo = ioreq.data as u32,
            VIRTIO_MMIO_QUEUE_AVAIL_HIGH => vq.avail_hi = ioreq.data as u32,
            VIRTIO_MMIO_INTERRUPT_ACK => {
                self.interrupt_state &= !(ioreq.data as u32);
            }
            VIRTIO_MMIO_DRIVER_FEATURES => {
                self.driver_features |=
                    ((ioreq.data as u32) as u64) << (32 * self.driver_features_sel);

                if self.driver_features_sel == 1 {
                    if (self.driver_features & (1 << VIRTIO_F_VERSION_1)) == 0 {
                        return Err(Error::MmioLegacyNotSupported);
                    }
                } else {
                    // Guest sends feature sel 1 first, followed by 0. Once that is done, lets
                    // negotiate features.
                    dev.gdev.lock().unwrap().negotiate_features(
                        self.driver_features,
                        VhostUserProtocolFeatures::XEN_MMAP,
                    )?;
                }
            }
            VIRTIO_MMIO_QUEUE_READY => {
                if ioreq.data == 1 {
                    self.init_vq(dev.guest.fe_domid)?;

                    // Wait for all virtqueues to get initialized.
                    if self.queues.len() == self.queues_count {
                        self.activate_device(dev, dev.guest.fe_domid)?;
                    }
                } else {
                    vq.ready = 0;
                    self.destroy_vq();
                }
            }
            VIRTIO_MMIO_QUEUE_NOTIFY => {
                // Handled in the Linux kernel, we bail on these EARLY to avoid racing with ioeventfd handler.
                log::warn!("unexpected VIRTIO_MMIO_QUEUE_NOTIFY"); // Something's wrong if we reached here
            }
            VIRTIO_MMIO_SHM_SEL => {}
            VIRTIO_MMIO_POOL_BASE_LOW => self.pool_base_lo = ioreq.data as u32,
            VIRTIO_MMIO_POOL_BASE_HIGH => self.pool_base_hi = ioreq.data as u32,
            VIRTIO_MMIO_POOL_LEN_LOW => self.pool_len_lo = ioreq.data as u32,
            VIRTIO_MMIO_POOL_LEN_HIGH => self.pool_len_hi = ioreq.data as u32,

            _ => return Err(Error::InvalidMmioAddr("write", offset)),
        }

        Ok(())
    }

    fn sort_regions(&mut self) {
        self.regions
            .sort_by(|a, b| a.start_addr().partial_cmp(&b.start_addr()).unwrap());
    }

    fn map_region(
        &mut self,
        addr: GuestAddress,
        size: usize,
        path: &str,
        flags: u32,
        data: u32,
    ) -> Result<()> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();

        let range = MmapRange::new(size, Some(FileOffset::new(file, 0)), addr, flags, data);
        let mapping = MmapRegion::from_range(range).unwrap();
        let region = GuestRegion::new(mapping, addr).unwrap();

        self.regions.push(region);

        Ok(())
    }

    // Maps entire guest address space in one region.
    //
    // The address received here is special as the kernel ORs the address with 0x8000000000000000
    // to mark it for grant mapping. If the memory mapping fails for a device here and address
    // doesn't have the top bit set, then either the guest kernel's DT doesn't have the required
    // iommu nodes or it is missing some Kconfig options.
    //
    // Hint: XEN_GRANT_DMA_ADDR_OFF in drivers/xen/grant-dma-ops.c.
    fn map_grant_region(&mut self, addr: u64, size: usize, domid: u16, flags: u32) -> Result<()> {
        if size == 0 {
            return Ok(());
        }

        self.map_region(
            GuestAddress(addr),
            size,
            "/dev/xen/gntdev",
            flags | MmapXenFlags::GRANT.bits(),
            domid as u32,
        )
    }

    // Maps virtqueues in advance.
    fn map_grant_queue_regions(&mut self, queue: &Queue, vq_size: usize, domid: u16) -> Result<()> {
        let mut size = vq_size * std::mem::size_of::<RawDescriptor>();
        self.map_grant_region(queue.desc_table(), size, domid, 0)?;

        size = vq_size * std::mem::size_of::<__virtio16>();
        size += std::mem::size_of::<vring_avail>();
        // Extra 2 bytes for vring_used_elem at the end of avail ring
        size += std::mem::size_of::<__virtio16>();
        self.map_grant_region(queue.avail_ring(), size, domid, 0)?;

        size = vq_size * std::mem::size_of::<vring_used_elem>();
        size += std::mem::size_of::<vring_used>();
        // Extra 2 bytes for vring_used_elem at the end of used ring
        size += std::mem::size_of::<__virtio16>();
        self.map_grant_region(queue.used_ring(), size, domid, 0)?;

        Ok(())
    }

    // Maps non-virtqueues memory with no advance map flag.
    fn map_grant_remaining_regions(&mut self, domid: u16) -> Result<()> {
        // Sort the already added regions by start address.
        self.sort_regions();

        let mut regions: Vec<GuestRegion> = self.regions.drain(..).collect();
        let mut offset = XEN_GRANT_ADDR_OFF;

        for region in &regions {
            let size = region.start_addr().0.saturating_sub(offset) as usize;
            self.map_grant_region(offset, size, domid, MmapXenFlags::NO_ADVANCE_MAP.bits())?;
            offset = region.start_addr().0 + region.len() + XC_PAGE_SIZE as u64 - 1;
            offset = (offset >> XC_PAGE_SHIFT) << XC_PAGE_SHIFT;
        }

        // Regions are mapped from address 0 until end of all virtqueues, lets map the rest now.
        self.map_grant_region(
            offset,
            self.guest_size
                .saturating_sub((offset - XEN_GRANT_ADDR_OFF) as usize),
            domid,
            MmapXenFlags::NO_ADVANCE_MAP.bits(),
        )?;
        self.regions.append(&mut regions);

        // Sort the already added regions by start address.
        self.sort_regions();

        Ok(())
    }

    fn init_vq(&mut self, domid: u16) -> Result<()> {
        let vq = self
            .vq
            .get_mut(self.queue_sel as usize)
            .ok_or(Error::InvalidMmioAddr("queue_sel", self.queue_sel as u64))?;
        let kick = vq.kick.try_clone().unwrap();
        let vq_size = vq.size;

        if vq_size == 0 {
            return Err(Error::InvalidMmioAddr("queue_num", 0));
        }

        let desc = ((vq.desc_hi as u64) << 32) | vq.desc_lo as u64;
        let avail = ((vq.avail_hi as u64) << 32) | vq.avail_lo as u64;
        let used = ((vq.used_hi as u64) << 32) | vq.used_lo as u64;

        if desc == 0 || avail == 0 || used == 0 {
            return Err(Error::UnexpectedVqInitState { desc, avail, used });
        }

        let mut queue = Queue::new(vq_size as u16)
            .map_err(|_| Error::InvalidMmioAddr("queue_num", vq_size as u64))?;
        queue.set_desc_table_address(Some((desc & 0xFFFFFFFF) as u32), Some((desc >> 32) as u32));
        queue.set_avail_ring_address(
            Some((avail & 0xFFFFFFFF) as u32),
            Some((avail >> 32) as u32),
        );
        queue.set_used_ring_address(Some((used & 0xFFFFFFFF) as u32), Some((used >> 32) as u32));
        queue.set_next_avail(0);

        vq.ready = 1;

        self.map_grant_queue_regions(&queue, vq_size as usize, domid)?;

        if self.queue_sel == 0 && !self.pool_registered {
            let base = ((self.pool_base_hi as u64) << 32) | self.pool_base_lo as u64;
            let len = ((self.pool_len_hi as u64) << 32) | self.pool_len_lo as u64;
            if base != 0 && len != 0 {
                self.map_grant_region(base, len as usize, domid, 0)?;
                self.pool_registered = true;
            }
        }

        self.queues.push((self.queue_sel as usize, queue, kick));

        Ok(())
    }

    fn destroy_vq(&mut self) {
        self.queues.drain(..);
    }

    fn mem(&mut self) -> GuestMemoryAtomic<GuestRegionCollection> {
        GuestMemoryAtomic::new(
            GuestRegionCollection::from_regions(self.regions.drain(..).collect()).unwrap(),
        )
    }

    fn activate_device(&mut self, dev: &XenDevice, domid: u16) -> Result<()> {
        // Map rest of the memory, now that all the queues are mapped.
        self.map_grant_remaining_regions(domid)?;

        dev.gdev.lock().unwrap().activate(
            self.mem(),
            dev.interrupt(),
            self.queues.drain(..).collect(),
        )?;
        Ok(())
    }

    pub fn io_event(&mut self, ioreq: &mut ioreq, dev: &XenDevice) -> Result<()> {
        let mut offset = ioreq.addr - self.addr;

        if offset >= VHOST_USER_CONFIG_OFFSET as u64 {
            offset -= VHOST_USER_CONFIG_OFFSET as u64;
            let gdev = &mut dev.gdev.lock().unwrap();

            match ioreq.dir() as u32 {
                IOREQ_READ => self.config_read(ioreq, gdev, offset),
                IOREQ_WRITE => self.config_write(ioreq, gdev, offset),
                _ => Err(Error::InvalidMmioDir(ioreq.dir())),
            }
        } else {
            match ioreq.dir() as u32 {
                IOREQ_READ => self.io_read(ioreq, dev, offset),
                IOREQ_WRITE => self.io_write(ioreq, dev, offset),
                _ => Err(Error::InvalidMmioDir(ioreq.dir())),
            }
        }
    }
}
