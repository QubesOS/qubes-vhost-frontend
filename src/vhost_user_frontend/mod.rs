// Copyright 2018 The Chromium OS Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE-BSD-3-Clause file.
//
// Copyright © 2019 Intel Corporation
//
// SPDX-License-Identifier: Apache-2.0 AND BSD-3-Clause

mod generic;
mod thread_helper;
mod vhost_user;

pub use self::generic::*;
pub(crate) use self::thread_helper::*;
pub use self::vhost_user::*;

use std::convert::TryFrom;
use std::fmt;

use virtio_queue::Queue;
use vm_memory::GuestMemoryAtomic;
use vm_memory::GuestMemoryBackend;
use vm_memory::{bitmap::AtomicBitmap, GuestAddress};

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
    VhostUserSetup(vhost_user::Error),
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

/// Helper for cloning a Queue since Queue doesn't implement Clone.
pub fn clone_queue(queue: &Queue) -> Queue {
    Queue::try_from(queue.state()).unwrap()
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
