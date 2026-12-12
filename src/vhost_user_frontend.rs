// Copyright 2018 The Chromium OS Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE-BSD-3-Clause file.
//
// Copyright © 2019 Intel Corporation
//
// Copyright 2022 Linaro Ltd. All Rights Reserved.
//          Viresh Kumar <viresh.kumar@linaro.org>
//
// Copyright © 2026 Invisible Things Lab
//
// SPDX-License-Identifier: Apache-2.0 AND BSD-3-Clause

use std::convert::TryFrom;
use std::convert::TryInto;
use std::fmt;
use std::io;
use std::os::unix::io::{AsRawFd, RawFd};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread::{sleep, Builder};
use std::time::{Duration, Instant};

use libc::EFD_NONBLOCK;
use vhost::vhost_user::message::{
    VhostUserConfigFlags, VhostUserHeaderFlag, VhostUserProtocolFeatures, VhostUserVirtioFeatures,
};
use vhost::vhost_user::{Frontend, VhostUserFrontend};
use vhost::{Error as VhostError, VhostBackend, VhostUserMemoryRegionInfo, VringConfigData};
use virtio_queue::{desc::RawDescriptor, Error as QueueError, Queue, QueueT};
use vm_memory::GuestAddressSpace;
use vm_memory::GuestMemoryAtomic;
use vm_memory::{
    bitmap::AtomicBitmap, GuestAddress, GuestMemoryBackend, GuestRegionCollectionError as MmapError,
};
use vmm_sys_util::epoll::{ControlOperation, Epoll, EpollEvent, EventSet};
use vmm_sys_util::eventfd::EventFd;

use crate::interrupt::XenInterrupt;

pub type GuestRegionCollection = vm_memory::GuestRegionCollection<GuestRegion>;
pub type GuestRegion = vm_memory::GuestRegionMmap<AtomicBitmap>;

/// An alias for `GuestMemoryAtomic<GuestRegionCollection>` to simplify code.
type GM = GuestMemoryAtomic<GuestRegionCollection>;

#[derive(Debug)]
pub enum ActivateError {
    BadActivate,
    // Failed to spawn thread
    ThreadSpawn(std::io::Error),
    /// Failed to setup vhost-user daemon.
    VhostUserSetup(Error),
}

pub type ActivateResult = std::result::Result<(), ActivateError>;

// Types taken from linux/virtio_ids.h
#[derive(Copy, Clone, Debug)]
#[repr(C)]
pub enum VirtioDeviceType {
    Net = 1,
    Block = 2,
    Console = 3,
    Rng = 4,
    Balloon = 5,
    Fs9P = 9,
    Gpu = 16,
    Input = 18,
    Vsock = 19,
    Iommu = 23,
    Mem = 24,
    Fs = 26,
    Pmem = 27,
    I2c = 34,
    Watchdog = 35, // Temporary until official number allocated
    Gpio = 41,
    Unknown = 0xFF,
}

impl From<&str> for VirtioDeviceType {
    fn from(t: &str) -> Self {
        match t {
            "net" => VirtioDeviceType::Net,
            "block" => VirtioDeviceType::Block,
            "console" => VirtioDeviceType::Console,
            "rng" => VirtioDeviceType::Rng,
            "balloon" => VirtioDeviceType::Balloon,
            "fs9p" => VirtioDeviceType::Fs9P,
            "9p" => VirtioDeviceType::Fs9P,
            "gpu" => VirtioDeviceType::Gpu,
            "input" => VirtioDeviceType::Input,
            "vsock" => VirtioDeviceType::Vsock,
            "iommu" => VirtioDeviceType::Iommu,
            "mem" => VirtioDeviceType::Mem,
            "fs" => VirtioDeviceType::Fs,
            "pmem" => VirtioDeviceType::Pmem,
            "i2c" => VirtioDeviceType::I2c,
            "watchdog" => VirtioDeviceType::Watchdog,
            "gpio" => VirtioDeviceType::Gpio,
            _ => VirtioDeviceType::Unknown,
        }
    }
}

impl fmt::Display for VirtioDeviceType {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            VirtioDeviceType::Net => "net",
            VirtioDeviceType::Block => "block",
            VirtioDeviceType::Console => "console",
            VirtioDeviceType::Rng => "rng",
            VirtioDeviceType::Balloon => "balloon",
            VirtioDeviceType::Gpu => "gpu",
            VirtioDeviceType::Fs9P => "9p",
            VirtioDeviceType::Input => "input",
            VirtioDeviceType::Vsock => "vsock",
            VirtioDeviceType::Iommu => "iommu",
            VirtioDeviceType::Mem => "mem",
            VirtioDeviceType::Fs => "fs",
            VirtioDeviceType::Pmem => "pmem",
            VirtioDeviceType::I2c => "i2c",
            VirtioDeviceType::Watchdog => "watchdog",
            VirtioDeviceType::Gpio => "gpio",
            VirtioDeviceType::Unknown => "UNKNOWN",
        })
    }
}

impl VirtioDeviceType {
    // Returns (number, size) of all queues
    pub fn queue_num_and_size(&self) -> (usize, usize) {
        match self {
            VirtioDeviceType::Console => (4, 128),
            VirtioDeviceType::Rng => (1, 1024),
            VirtioDeviceType::Gpu => (2, 1024),
            VirtioDeviceType::Input => (2, 1024),
            VirtioDeviceType::Vsock => (3, 1024),
            VirtioDeviceType::Fs => (2, 1024),
            VirtioDeviceType::I2c => (1, 1024),
            VirtioDeviceType::Gpio => (2, 256),
            _ => (0, 0),
        }
    }
}

/// Convert an absolute address into an address space (GuestMemory)
/// to a host pointer and verify that the provided size define a valid
/// range within a single memory region.
/// Return None if it is out of bounds or if addr+size overlaps a single region.
pub fn get_host_address_range<M: GuestMemoryBackend + ?Sized>(
    mem: &M,
    addr: GuestAddress,
    size: usize,
) -> Option<*mut u8> {
    if mem.check_range(addr, size) {
        Some(mem.get_host_address(addr).unwrap())
    } else {
        None
    }
}

#[derive(Debug, Clone)]
pub struct VhostUserConfig {
    pub socket: String,
    pub num_queues: usize,
    pub queue_size: u16,
}

#[derive(Debug)]
pub enum Error {
    /// Invalid available address.
    AvailAddress,
    /// Queue number  is not correct
    BadQueueNum,
    /// Invalid descriptor table address.
    DescriptorTableAddress,
    /// Connection to socket failed.
    VhostUserConnect,
    /// Get features failed.
    VhostUserGetFeatures(VhostError),
    /// Get queue max number failed.
    VhostUserGetQueueMaxNum(VhostError),
    /// Get protocol features failed.
    VhostUserGetProtocolFeatures(VhostError),
    /// Get vring base failed.
    VhostUserGetVringBase(VhostError),
    /// Set owner failed.
    VhostUserSetOwner(VhostError),
    /// Set features failed.
    VhostUserSetFeatures(VhostError),
    /// Set protocol features failed.
    VhostUserSetProtocolFeatures(VhostError),
    /// Set mem table failed.
    VhostUserSetMemTable(VhostError),
    /// Set vring num failed.
    VhostUserSetVringNum(VhostError),
    /// Set vring addr failed.
    VhostUserSetVringAddr(VhostError),
    /// Set vring base failed.
    VhostUserSetVringBase(VhostError),
    /// Set vring call failed.
    VhostUserSetVringCall(VhostError),
    /// Set vring kick failed.
    VhostUserSetVringKick(VhostError),
    /// Set vring enable failed.
    VhostUserSetVringEnable(VhostError),
    /// Invalid memory region.
    VhostUserMemoryRegion(MmapError),
    /// Invalid used address.
    UsedAddress,
    /// Failed getting the available index.
    GetAvailableIndex(QueueError),
}
pub type Result<T> = std::result::Result<T, Error>;

const MIN_NUM_QUEUES: usize = 1;
const KILL_EVENT: u64 = 1;
const HUP_EVENT: u64 = 16;

fn run_worker(sock_fd: RawFd, kill_evt: EventFd) -> std::result::Result<(), String> {
    let epoll = Epoll::new().map_err(|e| format!("epoll create: {e}"))?;

    epoll
        .ctl(
            ControlOperation::Add,
            kill_evt.as_raw_fd(),
            EpollEvent::new(EventSet::IN, KILL_EVENT),
        )
        .map_err(|e| format!("epoll ctl: {e}"))?;

    epoll
        .ctl(
            ControlOperation::Add,
            sock_fd,
            EpollEvent::new(EventSet::HANG_UP, HUP_EVENT),
        )
        .map_err(|e| format!("epoll ctl: {e}"))?;

    let mut events = vec![EpollEvent::new(EventSet::empty(), 0); 100];

    loop {
        let num = match epoll.wait(-1, &mut events[..]) {
            Ok(n) => n,
            Err(e) => {
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(format!("epoll wait: {e}"));
            }
        };

        for ev in events.iter().take(num) {
            match ev.data() {
                KILL_EVENT => return Ok(()),
                HUP_EVENT => return Err("backend hangup".to_string()),
                data => return Err(format!("unknown epoll event {}", data)),
            }
        }
    }
}

pub struct VhostUserDevice {
    fe: Frontend,
    sock_fd: RawFd,
    queue_indexes: Vec<usize>,
    acked_features: u64,
    vu_num_queues: usize,
    kill_evt: Option<EventFd>,
    exit_evt: EventFd,
    device_features: u64,
    device_type: u32,
    queue_sizes: Vec<u16>,
    name: String,
}

impl VhostUserDevice {
    /// Create a new vhost-user device
    pub fn new(
        vu_cfg: VhostUserConfig,
        exit_evt: EventFd,
        device_type: VirtioDeviceType,
    ) -> Result<VhostUserDevice> {
        let num_queues = vu_cfg.num_queues;

        let now = Instant::now();

        // Retry connecting for a full minute
        let fe = loop {
            match Frontend::connect(&vu_cfg.socket, num_queues as u64) {
                Ok(vu) => break vu,
                Err(err) => {
                    sleep(Duration::from_millis(100));

                    if now.elapsed().as_secs() >= 60 {
                        log::error!(
                            "Failed connecting the backend after trying for 1 minute: {:?}",
                            err
                        );
                        return Err(Error::VhostUserConnect);
                    }
                }
            }
        };

        let sock_fd = fe.as_raw_fd();
        let device_features = fe.get_features().map_err(Error::VhostUserGetFeatures)?;

        Ok(VhostUserDevice {
            fe,
            sock_fd,
            queue_indexes: Vec::new(),
            acked_features: 0,
            vu_num_queues: num_queues,
            kill_evt: None,
            exit_evt,
            device_features,
            device_type: device_type as u32,
            queue_sizes: vec![vu_cfg.queue_size; num_queues],
            name: device_type.to_string(),
        })
    }

    pub fn device_features(&self) -> u64 {
        self.device_features
    }

    pub fn device_type(&self) -> u32 {
        self.device_type
    }

    pub fn queue_max_sizes(&self) -> &[u16] {
        &self.queue_sizes
    }

    pub fn negotiate_features(
        &mut self,
        avail_features: u64,
        avail_protocol_features: VhostUserProtocolFeatures,
    ) -> Result<(u64, u64)> {
        let avail_protocol_features = avail_protocol_features
            | VhostUserProtocolFeatures::MQ
            | VhostUserProtocolFeatures::CONFIG
            | VhostUserProtocolFeatures::REPLY_ACK;

        // Virtio spec says following for VhostUserVirtioFeatures::PROTOCOL_FEATURES.bits():
        //
        // Bit 30 is used by qemu’s implementation to check for experimental early versions of
        // virtio which did not perform correct feature negotiation, and SHOULD NOT be negotiated.
        //
        // And so Linux clears it in available features. Lets set it forcefully here to make things
        // work.

        let avail_features = avail_features | VhostUserVirtioFeatures::PROTOCOL_FEATURES.bits();

        // Set vhost-user owner.
        self.fe.set_owner().map_err(Error::VhostUserSetOwner)?;

        // Get features from backend, do negotiation to get a feature collection which
        // both VMM and backend support.
        let backend_features = self
            .fe
            .get_features()
            .map_err(Error::VhostUserGetFeatures)?;
        let acked_features = avail_features & backend_features;

        let acked_protocol_features =
            if acked_features & VhostUserVirtioFeatures::PROTOCOL_FEATURES.bits() != 0 {
                let backend_protocol_features = self
                    .fe
                    .get_protocol_features()
                    .map_err(Error::VhostUserGetProtocolFeatures)?;

                let acked_protocol_features = avail_protocol_features & backend_protocol_features;

                self.fe
                    .set_protocol_features(acked_protocol_features)
                    .map_err(Error::VhostUserSetProtocolFeatures)?;

                acked_protocol_features
            } else {
                VhostUserProtocolFeatures::empty()
            };

        if avail_protocol_features.contains(VhostUserProtocolFeatures::REPLY_ACK)
            && acked_protocol_features.contains(VhostUserProtocolFeatures::REPLY_ACK)
        {
            self.fe.set_hdr_flags(VhostUserHeaderFlag::NEED_REPLY);
        }

        let backend_num_queues =
            if acked_protocol_features.bits() & VhostUserProtocolFeatures::MQ.bits() != 0 {
                self.fe
                    .get_queue_num()
                    .map_err(Error::VhostUserGetQueueMaxNum)? as usize
            } else {
                MIN_NUM_QUEUES
            };

        if self.vu_num_queues > backend_num_queues {
            log::error!("vhost-user-device requested too many queues ({}) since the backend only supports {}\n",
                self.vu_num_queues, backend_num_queues);
            return Err(Error::BadQueueNum);
        }

        self.acked_features = acked_features;

        Ok((acked_features, acked_protocol_features.bits()))
    }

    pub fn read_config(&mut self, offset: u64, data: &mut [u8]) {
        let len = data.len();
        let config_space: Vec<u8> = vec![0u8; len];
        let Ok((_, config_space)) = self.fe.get_config(
            offset as u32,
            len as u32,
            VhostUserConfigFlags::WRITABLE,
            config_space.as_slice(),
        ) else {
            log::warn!("Could not read_config, socket's dead!");
            let _ = self.exit_evt.write(1);
            return;
        };

        data.copy_from_slice(config_space.as_slice());
    }

    pub fn write_config(&mut self, offset: u64, data: &[u8]) {
        let Ok(()) = self
            .fe
            .set_config(offset as u32, VhostUserConfigFlags::WRITABLE, data)
        else {
            log::warn!("Could not write_config, socket's dead!");
            let _ = self.exit_evt.write(1);
            return;
        };
    }

    fn update_mem_table(&mut self, mem: &GuestRegionCollection) -> Result<()> {
        let mut regions = Vec::new();
        for region in mem.iter() {
            let info = VhostUserMemoryRegionInfo::try_from(region)
                .map_err(|_| Error::VhostUserMemoryRegion(MmapError::NoMemoryRegion))?;
            regions.push(info);
        }

        self.fe
            .set_mem_table(regions.as_slice())
            .map_err(Error::VhostUserSetMemTable)?;

        Ok(())
    }

    fn setup_vhost_user(
        &mut self,
        mem: &GuestRegionCollection,
        queues: Vec<(usize, Queue, EventFd)>,
        virtio_interrupt: &Arc<XenInterrupt>,
        acked_features: u64,
    ) -> Result<()> {
        self.fe
            .set_features(acked_features)
            .map_err(Error::VhostUserSetFeatures)?;

        // Let's first provide the memory table to the backend.
        self.update_mem_table(mem)?;

        // Send set_vring_num here, since it could tell backends, like SPDK,
        // how many virt queues to be handled, which backend required to know
        // at early stage.
        for (queue_index, queue, _) in queues.iter() {
            self.fe
                .set_vring_num(*queue_index, queue.size())
                .map_err(Error::VhostUserSetVringNum)?;
        }

        for (queue_index, queue, queue_evt) in queues.iter() {
            let actual_size: usize = queue.size().try_into().unwrap();

            let config_data = VringConfigData {
                queue_max_size: queue.max_size(),
                queue_size: queue.size(),
                flags: 0u32,
                desc_table_addr: get_host_address_range(
                    mem,
                    GuestAddress(queue.desc_table()),
                    actual_size * std::mem::size_of::<RawDescriptor>(),
                )
                .ok_or(Error::DescriptorTableAddress)? as u64,
                // The used ring is {flags: u16; idx: u16; virtq_used_elem [{id: u16, len: u16}; actual_size]},
                // i.e. 4 + (4 + 4) * actual_size.
                used_ring_addr: get_host_address_range(
                    mem,
                    GuestAddress(queue.used_ring()),
                    4 + actual_size * 8,
                )
                .ok_or(Error::UsedAddress)? as u64,
                // The used ring is {flags: u16; idx: u16; elem [u16; actual_size]},
                // i.e. 4 + (2) * actual_size.
                avail_ring_addr: get_host_address_range(
                    mem,
                    GuestAddress(queue.avail_ring()),
                    4 + actual_size * 2,
                )
                .ok_or(Error::AvailAddress)? as u64,
                log_addr: None,
            };

            self.fe
                .set_vring_addr(*queue_index, &config_data)
                .map_err(Error::VhostUserSetVringAddr)?;
            self.fe
                .set_vring_base(
                    *queue_index,
                    queue
                        .avail_idx(mem, Ordering::Acquire)
                        .map_err(Error::GetAvailableIndex)?
                        .0,
                )
                .map_err(Error::VhostUserSetVringBase)?;

            if let Some(eventfd) = virtio_interrupt.notifier() {
                self.fe
                    .set_vring_call(*queue_index, &eventfd)
                    .map_err(Error::VhostUserSetVringCall)?;
            }

            self.fe
                .set_vring_kick(*queue_index, queue_evt)
                .map_err(Error::VhostUserSetVringKick)?;

            self.queue_indexes.push(*queue_index);
        }

        for queue_index in self.queue_indexes.clone() {
            self.fe
                .set_vring_enable(queue_index, true)
                .map_err(Error::VhostUserSetVringEnable)?;
        }

        Ok(())
    }

    pub fn activate(
        &mut self,
        mem: GM,
        interrupt: Arc<XenInterrupt>,
        queues: Vec<(usize, Queue, EventFd)>,
    ) -> ActivateResult {
        if queues.len() < MIN_NUM_QUEUES {
            log::error!(
                "Number of enabled queues lower than min: {} vs {}",
                queues.len(),
                MIN_NUM_QUEUES
            );
            return Err(ActivateError::BadActivate);
        }

        let kill_evt = EventFd::new(EFD_NONBLOCK).map_err(|e| {
            log::error!("failed creating kill EventFd: {}", e);
            ActivateError::BadActivate
        })?;
        self.kill_evt = Some(kill_evt);

        self.setup_vhost_user(&mem.memory(), queues, &interrupt, self.acked_features)
            .map_err(ActivateError::VhostUserSetup)?;

        let kill_evt = self.kill_evt.as_ref().unwrap().try_clone().unwrap();
        let exit_evt = self.exit_evt.try_clone().unwrap();
        let panic_evt = exit_evt.try_clone().unwrap();
        let name = self.name.clone();
        let err_name = name.clone();
        let sock_fd = self.sock_fd;
        Builder::new()
            .name(name.clone())
            .spawn(move || {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if let Err(e) = run_worker(sock_fd, kill_evt) {
                        log::error!("Error running worker: {:?}", e);
                        let _ = exit_evt.write(1);
                    }
                }))
                .or_else(|_| {
                    log::error!("{} thread panicked", name);
                    panic_evt.write(1)
                })
                .ok();
            })
            .map_err(|e| {
                log::error!("Failed to spawn thread for {}: {}", err_name, e);
                ActivateError::ThreadSpawn(e)
            })?;

        Ok(())
    }

    fn reset_vhost_user(&mut self) -> Result<()> {
        for queue_index in self.queue_indexes.drain(..) {
            self.fe
                .set_vring_enable(queue_index, false)
                .map_err(Error::VhostUserSetVringEnable)?;

            self.fe
                .get_vring_base(queue_index)
                .map_err(Error::VhostUserGetVringBase)?;
        }

        Ok(())
    }

    pub fn reset(&mut self) {
        if let Err(e) = self.reset_vhost_user() {
            log::error!("Failed to reset vhost-user daemon: {:?}", e);
        }

        if let Some(kill_evt) = self.kill_evt.take() {
            // Ignore the result because there is nothing we can do about it.
            let _ = kill_evt.write(1);
        }
    }
}

impl Drop for VhostUserDevice {
    fn drop(&mut self) {
        if let Some(kill_evt) = self.kill_evt.take() {
            if let Err(e) = kill_evt.write(1) {
                log::error!("failed to kill vhost-user device: {:?}", e);
            }
        }
    }
}
