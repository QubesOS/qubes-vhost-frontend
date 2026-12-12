// Copyright 2022 Linaro Ltd. All Rights Reserved.
//          Viresh Kumar <viresh.kumar@linaro.org>
//
// SPDX-License-Identifier: Apache-2.0

use std::io;
use std::os::unix::io::AsRawFd;
use std::sync::{Arc, Mutex};
use std::thread::Builder;

use libc::EFD_NONBLOCK;
use vhost::vhost_user::message::{
    VhostUserConfigFlags, VhostUserProtocolFeatures, VhostUserVirtioFeatures,
};
use vhost::vhost_user::VhostUserFrontend;
use virtio_queue::Queue;
use vmm_sys_util::epoll::{ControlOperation, Epoll, EpollEvent, EventSet};
use vmm_sys_util::eventfd::EventFd;

use crate::interrupt::XenInterrupt;

use super::{ActivateError, ActivateResult, Error, Result, VhostUserHandle, VirtioDeviceType, GM};
use vm_memory::GuestAddressSpace;

const MIN_NUM_QUEUES: usize = 1;
const KILL_EVENT: u64 = 1;
const HUP_EVENT: u64 = 16;

fn run_worker(
    vu: Arc<Mutex<VhostUserHandle>>,
    kill_evt: EventFd,
) -> std::result::Result<(), String> {
    let epoll = Epoll::new().map_err(|e| format!("epoll create: {e}"))?;

    epoll
        .ctl(
            ControlOperation::Add,
            kill_evt.as_raw_fd(),
            EpollEvent::new(EventSet::IN, KILL_EVENT),
        )
        .map_err(|e| format!("epoll ctl: {e}"))?;

    let sock_fd = vu.lock().unwrap().socket_handle().as_raw_fd();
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

pub struct Generic {
    vu: Option<Arc<Mutex<VhostUserHandle>>>,
    acked_features: u64,
    acked_protocol_features: u64,
    vu_num_queues: usize,
    guest_memory: Option<GM>,
    kill_evt: Option<EventFd>,
    exit_evt: EventFd,
    device_features: u64,
    device_type: u32,
    queue_sizes: Vec<u16>,
    name: String,
}

impl Generic {
    /// Create a new vhost-user device
    pub fn new(
        vu_cfg: super::VhostUserConfig,
        exit_evt: EventFd,
        device_type: VirtioDeviceType,
    ) -> Result<Generic> {
        let num_queues = vu_cfg.num_queues;

        let vu = VhostUserHandle::connect_vhost_user(&vu_cfg.socket, num_queues as u64)?;
        let device_features = vu.device_features()?;

        Ok(Generic {
            vu: Some(Arc::new(Mutex::new(vu))),
            acked_features: 0,
            acked_protocol_features: 0,
            vu_num_queues: num_queues,
            guest_memory: None,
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
        let mut vu = self.vu.as_ref().unwrap().lock().unwrap();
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

        let (acked_features, acked_protocol_features) =
            vu.negotiate_features_vhost_user(avail_features, avail_protocol_features)?;

        let backend_num_queues =
            if acked_protocol_features & VhostUserProtocolFeatures::MQ.bits() != 0 {
                vu.socket_handle()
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
        self.acked_protocol_features = acked_protocol_features;

        Ok((acked_features, acked_protocol_features))
    }

    pub fn read_config(&self, offset: u64, data: &mut [u8]) {
        let mut vu = self.vu.as_ref().unwrap().lock().unwrap();
        let len = data.len();
        let config_space: Vec<u8> = vec![0u8; len];
        let Ok((_, config_space)) = vu.socket_handle().get_config(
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
        let mut vu = self.vu.as_ref().unwrap().lock().unwrap();
        let Ok(()) =
            vu.socket_handle()
                .set_config(offset as u32, VhostUserConfigFlags::WRITABLE, data)
        else {
            log::warn!("Could not write_config, socket's dead!");
            let _ = self.exit_evt.write(1);
            return;
        };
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
        self.guest_memory = Some(mem.clone());

        let vu = match &self.vu {
            Some(vu) => vu.clone(),
            None => {
                log::error!("Missing vhost-user handle");
                return Err(ActivateError::BadActivate);
            }
        };

        vu.lock()
            .unwrap()
            .setup_vhost_user(&mem.memory(), queues, &interrupt, self.acked_features)
            .map_err(ActivateError::VhostUserSetup)?;

        let kill_evt = self.kill_evt.as_ref().unwrap().try_clone().unwrap();
        let exit_evt = self.exit_evt.try_clone().unwrap();
        let panic_evt = exit_evt.try_clone().unwrap();
        let name = self.name.clone();
        let err_name = name.clone();
        Builder::new()
            .name(name.clone())
            .spawn(move || {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if let Err(e) = run_worker(vu, kill_evt) {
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

    pub fn reset(&mut self) {
        if let Some(vu) = &self.vu {
            if let Err(e) = vu.lock().unwrap().reset_vhost_user() {
                log::error!("Failed to reset vhost-user daemon: {:?}", e);
            }
        }

        if let Some(kill_evt) = self.kill_evt.take() {
            // Ignore the result because there is nothing we can do about it.
            let _ = kill_evt.write(1);
        }
    }

    pub fn shutdown(&mut self) {
        self.vu = None;
    }
}

impl Drop for Generic {
    fn drop(&mut self) {
        if let Some(kill_evt) = self.kill_evt.take() {
            if let Err(e) = kill_evt.write(1) {
                log::error!("failed to kill vhost-user device: {:?}", e);
            }
        }
    }
}
