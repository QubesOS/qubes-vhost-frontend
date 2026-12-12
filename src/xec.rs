// Copyright 2022-2023 Linaro Ltd. All Rights Reserved.
//          Viresh Kumar <viresh.kumar@linaro.org>
//
// SPDX-License-Identifier: Apache-2.0

use std::os::fd::AsRawFd;

use super::{Result, xfm::XenForeignMemory};
use vmm_sys_util::eventfd::EventFd;
use xen_ioctls::XenEventChannelHandle;

pub struct XenEventChannel {
    channel: XenEventChannelHandle,
    ports: Vec<u32>,
}

impl XenEventChannel {
    pub fn new() -> Result<Self> {
        let channel = XenEventChannelHandle::new()?;

        Ok(Self {
            channel,
            ports: Vec::new(),
        })
    }

    pub fn ports(&self) -> &[u32] {
        &self.ports
    }

    pub fn just_bind(&mut self, domid: u16, remote_port: u32) -> Result<u32> {
        let x = self.channel.bind_interdomain(domid as u32, remote_port)?;
        self.ports.push(x);
        Ok(x)
    }

    pub fn bind(&mut self, xfm: &XenForeignMemory, domid: u16, vcpus: u32) -> Result<()> {
        for cpu in 0..vcpus {
            let ioreq = xfm.ioreq(cpu)?;

            self.ports.push(
                self.channel
                    .bind_interdomain(domid as u32, ioreq.vp_eport)?,
            );
        }
        Ok(())
    }

    pub fn unbind(&self) {
        for port in &self.ports {
            if self.channel.unbind(*port).is_err() {
                log::error!("XenEventChannel: Failed to unbind port: {}", *port);
            }
        }
    }

    pub fn fd(&self) -> Result<u32> {
        Ok(self.channel.fd()? as u32)
    }

    pub fn pending(&mut self) -> Result<(u32, u32)> {
        let port = self.channel.pending()?;
        let cpu = self.ports.iter().position(|&x| x == port).unwrap();
        Ok((port, cpu as u32))
    }

    pub fn unmask(&mut self, port: u32) -> Result<()> {
        Ok(self.channel.unmask(port)?)
    }

    pub fn notify(&self, port: u32) -> Result<()> {
        self.channel.notify(port)?;
        Ok(())
    }

    pub fn assign_eventfd(&mut self, port: u32, fd: &EventFd) -> Result<()> {
        Ok(self.channel.assign_eventfd(port, fd.as_raw_fd())?)
    }
}

impl Drop for XenEventChannel {
    fn drop(&mut self) {
        self.unbind();
    }
}
