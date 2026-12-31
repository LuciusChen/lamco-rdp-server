//! Keep local input paused only while a signed-in client has a working capture.
//! The helper owns the rollback. Its stdin closes even if the server is killed.

use std::{
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::watch,
    time::timeout,
};

use crate::session::strategies::portal_generic::SeatGate;

pub(super) struct ExclusiveSeat {
    pub(super) name: String,
    pub(super) gate: Arc<SeatGate>,
    requested: watch::Sender<bool>,
}

impl ExclusiveSeat {
    pub(super) fn new(name: String) -> Arc<Self> {
        Arc::new(Self {
            name,
            gate: Arc::default(),
            requested: watch::Sender::new(false),
        })
    }

    pub(super) fn acquire(&self, connected: &AtomicBool) {
        self.requested.send_if_modified(|requested| {
            if *requested || !connected.load(Ordering::Acquire) {
                return false;
            }
            *requested = true;
            true
        });
    }

    pub(super) fn release(&self) {
        self.requested.send_modify(|requested| {
            self.gate.deactivate();
            *requested = false;
        });
    }

    pub(super) async fn run(&self) -> anyhow::Error {
        let mut requested = self.requested.subscribe();
        loop {
            if requested.wait_for(|active| *active).await.is_err() {
                return anyhow::anyhow!("labwc seat channel closed");
            }
            if let Err(e) = self.hold(&mut requested).await {
                self.gate.deactivate();
                return e.context("labwc seat control failed");
            }
        }
    }

    async fn hold(&self, requested: &mut watch::Receiver<bool>) -> Result<()> {
        let mut child = Command::new("lamco-labwc-seat")
            .arg(&self.name)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("starting lamco-labwc-seat")?;
        let mut pulse = child.stdin.take().context("seat control pipe")?;
        let mut reply = child.stdout.take().context("seat reply pipe")?;
        let ready = timeout(Duration::from_secs(5), reply.read_u8()).await??;
        ensure!(ready == b'1', "labwc seat not ready");
        {
            let held = requested.borrow();
            if *held && !requested.has_changed()? {
                self.gate.activate()?;
                tracing::info!(output = self.name, "Remote client has the labwc seat");
            }
        }
        loop {
            tokio::select! {
                _ = requested.changed() => break,
                status = child.wait() => anyhow::bail!("seat helper exited early: {}", status?),
                () = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
            pulse.write_u8(1).await?;
        }
        self.gate.deactivate();
        drop(pulse);
        let status = timeout(Duration::from_secs(5), child.wait()).await??;
        ensure!(status.success(), "restoring labwc seat: {status}");
        tracing::info!("Local labwc seat restored");
        Ok(())
    }
}
