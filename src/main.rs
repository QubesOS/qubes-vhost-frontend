// Copyright 2022-2023 Linaro Ltd. All Rights Reserved.
//          Viresh Kumar <viresh.kumar@linaro.org>
//
// SPDX-License-Identifier: Apache-2.0

mod device;
mod epoll;
mod frontend;
mod guest;
mod interrupt;
mod mmio;
mod vhost_user_frontend;
mod xdm;
mod xec;
mod xfm;
mod xs;

use std::{
    io::{self, BufWriter, Write},
    sync::mpsc,
    thread::Builder,
};

use frontend::XenFrontend;
use log::error;
use xs::XsHandle;

pub const BACKEND_PATH: &str = "backend/virtio_mmio";

/// Result for xen-vhost-frontend operations
pub type Result<T> = std::result::Result<T, Error>;

/// Error codes for xen-vhost-frontend operations
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Invalid Domain info, len {0:?}, domid expected {1:?} info length {2:?}")]
    InvalidDomainInfo(usize, u16, usize),
    #[error("Invalid MMIO {0:} Address {1:?}")]
    InvalidMmioAddr(&'static str, u64),
    #[error("MMIO Legacy not supported by Guest")]
    MmioLegacyNotSupported,
    #[error("Invalid feature select {0:}")]
    InvalidFeatureSel(u32),
    #[error("Invalid MMIO direction {0:}")]
    InvalidMmioDir(u8),
    #[error("Device not supported: {0:}")]
    XenDevNotSupported(u32),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    VhostUser(#[from] vhost_user_frontend::Error),
    #[error(transparent)]
    Parse(#[from] std::num::ParseIntError),
    #[error("Xen Bus Invalid State")]
    XBInvalidState,
    #[error("Timed out waiting for Xen Bus state")]
    XBStateTimeout,
    #[error("Expected virtqueue state to be zero, but got: desc:{desc} avail:{avail} used:{used}")]
    UnexpectedVqInitState { desc: u64, avail: u64, used: u64 },
}

struct Logger {
    log_tx: mpsc::Sender<String>,
}

impl log::Log for Logger {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        let msg = format!(
            "[{}][{}] {}\n",
            record.level(),
            record.target(),
            record.args()
        );
        let _ = self.log_tx.send(msg);
    }

    fn flush(&self) {}
}

fn main() -> Result<()> {
    let (log_tx, log_rx) = mpsc::channel();
    log::set_boxed_logger(Box::new(Logger { log_tx })).unwrap();
    log::set_max_level(log::LevelFilter::Info);
    std::thread::spawn(move || {
        let mut stderr = BufWriter::new(io::stderr().lock());
        while let Ok(msg) = log_rx.recv() {
            let _ = write!(stderr, "{}", msg);
            let _ = stderr.flush();
        }
    });

    let frontend = XenFrontend::new()?;
    let mut xsh = XsHandle::new_with_epoll()?;
    xsh.create_watch(BACKEND_PATH.to_string(), BACKEND_PATH.to_string())?;

    if let Ok(notify_socket) = std::env::var("NOTIFY_SOCKET") {
        let sock = std::os::unix::net::UnixDatagram::unbound()?;
        sock.connect(if let Some(s) = notify_socket.strip_prefix('@') {
            format!("\0{s}")
        } else {
            notify_socket
        })?;
        sock.send(b"READY=1")?;
    }

    loop {
        let (fe_domid, dev_id, new) = xsh.wait_for_device()?;

        // Handle events in individual threads, in order to support multiple
        // devices / guests.
        let f = frontend.clone();
        frontend.push(
            Builder::new()
                .name(format!("frontend {} - {}", fe_domid, dev_id))
                .spawn(move || {
                    if new {
                        if let Err(e) = f.add_device(fe_domid, dev_id) {
                            error!("Failed to add device {fe_domid}/{dev_id}: {e}");
                        }
                    } else {
                        f.remove_device(fe_domid, dev_id);
                    }
                })
                .unwrap(),
        );
    }
}
