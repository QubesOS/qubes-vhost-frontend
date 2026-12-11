// Copyright 2022-2023 Linaro Ltd. All Rights Reserved.
//          Viresh Kumar <viresh.kumar@linaro.org>
//
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use vmm_sys_util::eventfd::EventFd;

use crate::xec::XenEventChannel;

pub struct XenInterrupt {
    // Single EventFd is enough for any number of queues as there is a single underlying interrupt
    // to guest anyway.
    call: EventFd,
}

impl XenInterrupt {
    pub fn new(chan: &mut XenEventChannel, port: u32) -> Arc<Self> {
        let call = EventFd::new(0).unwrap();

        let xen_int = Arc::new(XenInterrupt {
            call: call.try_clone().unwrap(),
        });

        chan.assign_eventfd(port, &call).unwrap();

        xen_int
    }

    pub fn notifier(&self) -> Option<EventFd> {
        Some(self.call.try_clone().unwrap())
    }
}
