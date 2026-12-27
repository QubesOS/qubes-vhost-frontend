// Copyright 2022-2023 Linaro Ltd. All Rights Reserved.
//          Viresh Kumar <viresh.kumar@linaro.org>
//
// SPDX-License-Identifier: Apache-2.0

use std::sync::{
    Arc, LazyLock, Mutex,
    atomic::{AtomicBool, Ordering},
};

use crate::vhost_user_frontend::{SUPPORTED_DEVICES, VhostUserDevice};
use vmm_sys_util::eventfd::{EFD_NONBLOCK, EventFd};
use xen_bindings::bindings::{
    ioreq, xenbus_state_XenbusStateClosed, xenbus_state_XenbusStateClosing,
    xenbus_state_XenbusStateConnected, xenbus_state_XenbusStateInitWait,
    xenbus_state_XenbusStateInitialised, xenbus_state_XenbusStateInitialising,
};

use crate::xec::XenEventChannel;

use super::{Error, Result, XsHandle, guest::XenGuest, interrupt::XenInterrupt, mmio::XenMmio};

pub const VIRTIO_MMIO_IO_SIZE: u64 = 0x200;

pub struct XenDevice {
    pub gdev: Mutex<VhostUserDevice>,
    pub mmio: Mutex<XenMmio>,
    pub xsh: XsHandle,
    pub dev_id: u32,
    pub addr: u64,
    pub guest: Arc<XenGuest>,
    pub dead_evt: EventFd,
    interrupt: Arc<XenInterrupt>,
    _xec: XenEventChannel, // Store to avoid tearing channel down
    be: String,
    fe: String,
    exited: AtomicBool,
}

impl XenDevice {
    pub fn new(dev_id: u32, guest: Arc<XenGuest>) -> Result<Arc<Self>> {
        let mut xsh = XsHandle::new()?;
        let (be, fe) = xsh.connect_dom(dev_id, guest.fe_domid)?;

        let type_id = xsh.read_int(&be, "type")?;
        let addr = xsh.read_int64(&be, "base")?;

        // Ask the guest to set up its resources
        xsh.write_int(&be, "state", xenbus_state_XenbusStateInitWait)?;

        match Self::setup(xsh, be.clone(), fe, guest, dev_id, type_id, addr) {
            Ok(dev) => Ok(dev),
            Err(e) => {
                if let Ok(xsh) = XsHandle::new() {
                    xsh.write_int(&be, "state", xenbus_state_XenbusStateClosed)
                        .ok();
                }
                Err(e)
            }
        }
    }

    fn setup(
        xsh: XsHandle,
        be: String,
        fe: String,
        guest: Arc<XenGuest>,
        dev_id: u32,
        type_id: u32,
        addr: u64,
    ) -> Result<Arc<Self>> {
        // Wait for the guest to finish setting them up
        let state = xsh.wait_state(&fe, 1 << xenbus_state_XenbusStateInitialised)?;
        if state != xenbus_state_XenbusStateInitialised {
            return Err(Error::XBInvalidState);
        }

        let evtchn = xsh.read_int(&fe, "event-channel")? as u32;

        let mut xec = XenEventChannel::new()?;
        let local_evtch = xec.just_bind(guest.fe_domid, evtchn)?;

        let Some(dev) = SUPPORTED_DEVICES.iter().find(|dev| dev.id == type_id) else {
            return Err(Error::XenDevNotSupported(type_id));
        };

        const RUNTIME_DIR: LazyLock<String> = LazyLock::new(|| {
            std::env::var("RUNTIME_DIRECTORY")
                .map(|x| x.trim_end_matches('/').to_owned())
                .unwrap_or_else(|_| "/run/qubes-virtio".to_owned())
        });
        let socket = format!("{}/{}/{}.sock", *RUNTIME_DIR, guest.fe_domid, dev.name);

        log::info!(
            "Connecting to {} device backend over {} socket..",
            dev.name,
            socket
        );

        let dead_evt = EventFd::new(EFD_NONBLOCK).unwrap();
        let gdev = VhostUserDevice::new(
            &socket,
            dev.num_queues,
            dev.queue_size,
            dead_evt.try_clone().unwrap(),
            dev.id,
            dev.name,
        )?;

        let mmio = XenMmio::new(&gdev, guest.clone(), addr)?;

        let interrupt = XenInterrupt::new(&mut xec, local_evtch);

        let dev = Arc::new(Self {
            gdev: Mutex::new(gdev),
            mmio: Mutex::new(mmio),
            xsh,
            dev_id,
            addr,
            guest,
            dead_evt,
            interrupt,
            _xec: xec,
            be,
            fe,
            exited: AtomicBool::new(false),
        });
        Ok(dev)
    }

    pub fn interrupt(&self) -> Arc<XenInterrupt> {
        self.interrupt.clone()
    }

    pub fn setup_ioreq(&self) -> Result<()> {
        if self.guest.mapped.lock().unwrap().insert(self.addr) {
            let res = self
                .guest
                .xdm
                .lock()
                .unwrap()
                .map_io_range_to_ioreq_server(self.addr, VIRTIO_MMIO_IO_SIZE);

            if let Err(e) = res {
                self.guest.mapped.lock().unwrap().remove(&self.addr);
                return Err(e);
            }
        }
        self.xsh
            .write_int(&self.be, "state", xenbus_state_XenbusStateConnected)?;
        Ok(())
    }

    fn clear_ioeventfds(&self) {
        // Clone kicks under mmio lock, then drop it before locking xfm/xec/xdm.
        let kicks = self.mmio.lock().unwrap().clone_kicks();
        if let Err(e) = XenMmio::clear_ioeventfds(&self.guest, self.addr, &kicks) {
            log::error!(
                "failed to clear ioeventfds for device {} / {}: {e}",
                self.guest.fe_domid,
                self.dev_id
            );
        }
    }

    pub fn destroy_ioreq(&self) -> Result<()> {
        self.guest.mapped.lock().unwrap().remove(&self.addr);
        self.clear_ioeventfds();
        self.guest
            .xdm
            .lock()
            .unwrap()
            .ummap_io_range_from_ioreq_server(self.addr, VIRTIO_MMIO_IO_SIZE)?;
        self.xsh
            .write_int(&self.be, "state", xenbus_state_XenbusStateClosed)?;
        Ok(())
    }

    pub fn close(&self) {
        // Fast path: keep range mapped for the tearing-down guest;
        // still deassign (kernel matches on pointer value only).
        self.clear_ioeventfds();
        self.xsh
            .write_int(&self.be, "state", xenbus_state_XenbusStateClosed)
            .ok();
    }

    pub fn io_event(&self, ioreq: &mut ioreq) -> Result<()> {
        self.mmio.lock().unwrap().io_event(ioreq, self)
    }

    pub fn exit(&self) {
        self.teardown(true);
    }

    pub fn exit_fast(&self) {
        self.teardown(false);
    }

    fn teardown(&self, wait_for_guest: bool) {
        if self.exited.swap(true, Ordering::SeqCst) {
            return;
        }

        if wait_for_guest {
            // The guest must release the device before we tear down its resources.
            self.xsh
                .write_int(&self.be, "state", xenbus_state_XenbusStateClosing)
                .ok();
            self.xsh
                .wait_state(&self.fe, 1 << xenbus_state_XenbusStateInitialising)
                .ok();
        }

        self.gdev.lock().unwrap().reset();

        if wait_for_guest {
            self.destroy_ioreq().ok();
        } else {
            self.close();
        }
    }
}
