// Copyright 2022-2023 Linaro Ltd. All Rights Reserved.
//          Viresh Kumar <viresh.kumar@linaro.org>
//
// SPDX-License-Identifier: Apache-2.0

use std::{
    os::unix::io::AsRawFd,
    sync::{Arc, Mutex, atomic::Ordering, atomic::fence},
    thread::{Builder, JoinHandle},
};

use virtio_bindings::virtio_mmio::VIRTIO_MMIO_QUEUE_NOTIFY;
use vmm_sys_util::eventfd::{EFD_NONBLOCK, EventFd};
use xen_bindings::bindings::{
    IOREQ_TYPE_COPY, IOREQ_TYPE_INVALIDATE, STATE_IOREQ_INPROCESS, STATE_IOREQ_READY,
    STATE_IORESP_READY,
};

use super::{
    Error, Result, device::XenDevice, epoll::XenEpoll, xdm::XenDeviceModel, xec::XenEventChannel,
    xfm::XenForeignMemory,
};

#[derive(Default)]
struct GuestDevices(Vec<Arc<XenDevice>>);

impl GuestDevices {
    fn push(&mut self, dev: Arc<XenDevice>) {
        self.0.push(dev);
    }

    fn remove(&mut self, dev_id: u32) -> Option<Arc<XenDevice>> {
        self.0
            .iter()
            .position(|dev| dev.dev_id == dev_id)
            .map(|pos| self.0.remove(pos))
    }

    fn find(&self, addr: u64) -> Option<Arc<XenDevice>> {
        self.0
            .iter()
            .find(|dev| addr >= dev.addr && addr < dev.addr + 0x200)
            .cloned()
    }

    fn find_by_fd(&self, fd: i32) -> Option<Arc<XenDevice>> {
        self.0
            .iter()
            .find(|dev| dev.dead_evt.as_raw_fd() == fd)
            .cloned()
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

pub struct XenGuest {
    pub xdm: Mutex<XenDeviceModel>,
    pub xec: Mutex<XenEventChannel>,
    pub xfm: Mutex<XenForeignMemory>,
    pub fe_domid: u16,
    devices: Mutex<GuestDevices>,
    pub mapped: Mutex<std::collections::HashSet<u64>>,
    handle: Mutex<Option<JoinHandle<()>>>,
    exit: EventFd,
    epoll: Arc<XenEpoll>,
}

// SAFETY: `XenForeignMemory` holds a raw pointer; access to it is
// serialized by the surrounding `Mutex` in `XenGuest`.
unsafe impl Send for XenGuest {}
unsafe impl Sync for XenGuest {}

impl XenGuest {
    pub fn new(fe_domid: u16) -> Result<Arc<Self>> {
        let mut xdm = XenDeviceModel::new(fe_domid)?;
        xdm.create_ioreq_server()?;

        let mut xfm = XenForeignMemory::new()?;
        xfm.map_resource(fe_domid, xdm.ioserver_id())?;
        xdm.set_ioreq_server_state(1)?;

        let mut xec = XenEventChannel::new()?;
        xec.bind(&xfm, fe_domid, xdm.vcpus())?;

        let exit = EventFd::new(EFD_NONBLOCK).unwrap();
        let epoll = Arc::new(XenEpoll::new(vec![exit.as_raw_fd(), xec.fd()? as i32])?);

        let guest = Arc::new(Self {
            xdm: Mutex::new(xdm),
            xec: Mutex::new(xec),
            xfm: Mutex::new(xfm),
            fe_domid,
            devices: Mutex::new(GuestDevices::default()),
            mapped: Mutex::new(Default::default()),
            handle: Mutex::new(None),
            exit,
            epoll,
        });

        guest.clone().setup_events()?;
        Ok(guest)
    }

    pub fn add_device(self: Arc<Self>, dev_id: u32) -> Result<Arc<XenDevice>> {
        let dev = XenDevice::new(dev_id, self.clone())?;
        self.epoll.add(dev.dead_evt.as_raw_fd())?;
        self.devices.lock().unwrap().push(dev.clone());

        log::info!("Created device {} / {}", self.fe_domid, dev_id);
        Ok(dev)
    }

    pub fn remove_device(&self, dev_id: u32) {
        let dev = self.devices.lock().unwrap().remove(dev_id);

        if let Some(dev) = dev {
            log::info!("Removed device {} / {}", self.fe_domid, dev_id);
            dev.exit();
        }
    }

    fn device_dead(&self, fd: i32) {
        let dev = self
            .devices
            .lock()
            .unwrap()
            .find_by_fd(fd)
            .filter(|dev| dev.dead_evt.read().is_ok());

        if let Some(dev) = dev {
            self.devices.lock().unwrap().remove(dev.dev_id);
            log::info!("Device {} / {} is gone", self.fe_domid, dev.dev_id);
            dev.exit_fast();
        }
    }

    fn io_event(&self) -> Result<()> {
        let mut xec = self.xec.lock().unwrap();
        let xfm = self.xfm.lock().unwrap();

        let (port, cpu) = xec.pending()?;
        xec.unmask(port)?;

        let ioreq = xfm.ioreq(cpu)?;
        if ioreq.state() != STATE_IOREQ_READY as u8 {
            return Ok(());
        }

        // Don't even *take* notifications that have kernel ioeventfds, avoid completion race
        if ioreq.type_ as u32 == IOREQ_TYPE_COPY {
            let devices = self.devices.lock().unwrap();
            if let Some(dev) = devices.find(ioreq.addr)
                && ioreq.addr - dev.addr == VIRTIO_MMIO_QUEUE_NOTIFY as u64
            {
                return Ok(());
            }
        }

        // Memory barrier
        fence(Ordering::SeqCst);

        ioreq.set_state(STATE_IOREQ_INPROCESS as u8);

        match ioreq.type_ as u32 {
            IOREQ_TYPE_COPY => {
                let dev = self.devices.lock().unwrap().find(ioreq.addr);

                match dev {
                    Some(dev) => {
                        if let Err(e) = dev.io_event(ioreq) {
                            log::error!("guest {}: ioreq failed: {e}", self.fe_domid);
                            ioreq.data = 0;

                            if matches!(e, Error::VhostUser(_)) {
                                dev.dead_evt.write(1).ok();
                            }
                        }
                    }

                    // Answer with zeros so the vcpu never blocks on a dead device.
                    None => ioreq.data = 0,
                }
            }

            IOREQ_TYPE_INVALIDATE => log::debug!("Invalidate Ioreq type is Not implemented"),
            t => log::warn!("Ioreq type unknown: {}", t),
        }

        // Memory barrier
        fence(Ordering::SeqCst);

        ioreq.set_state(STATE_IORESP_READY as u8);

        // Memory barrier
        fence(Ordering::SeqCst);

        xec.notify(port)?;

        Ok(())
    }

    fn setup_events(self: Arc<Self>) -> Result<()> {
        let efd = self.exit.as_raw_fd();
        let xfd = self.xec.lock().unwrap().fd()? as i32;
        let epoll = self.epoll.clone();
        let guest = self.clone();

        *self.handle.lock().unwrap() = Some(
            Builder::new()
                .name(format!("guest {}", self.fe_domid))
                .spawn(move || {
                    while let Ok(fd) = epoll.wait() {
                        // Exit event received
                        if fd == efd {
                            break;
                        }

                        if fd == xfd {
                            guest.io_event().ok();
                        } else {
                            guest.device_dead(fd);
                        }
                    }
                })
                .unwrap(),
        );

        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.devices.lock().unwrap().is_empty()
    }

    pub fn exit(&self) {
        let _ = self.exit.write(1);
        if let Some(handle) = self.handle.lock().unwrap().take() {
            if handle.join().is_err() {
                log::error!("guest {} event thread panicked", self.fe_domid);
            }
        }
    }
}
