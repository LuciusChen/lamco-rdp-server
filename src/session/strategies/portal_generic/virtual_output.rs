//! The parent of a single nested labwc. Only labwc gets the other end of
//! the socket pair. A GLES2 child can deliver linear buffers directly.
//! A pixman child continues to supply portal-generic capture.
use std::{
    collections::BTreeSet,
    env,
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::UnixStream,
    },
    path::PathBuf,
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use nix::sys::socket::{getsockopt, sockopt::PeerCredentials};
use tokio::{
    io::unix::AsyncFd,
    process::Command,
    sync::mpsc,
    time::{Instant, MissedTickBehavior},
};
use wayland_protocols::xdg::shell::server::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_server::{
    Client, DataInit, Dispatch, Display, DisplayHandle, GlobalDispatch, New, Resource,
    protocol::{
        wl_buffer, wl_callback, wl_compositor, wl_region, wl_seat, wl_shm, wl_shm_pool, wl_surface,
        wl_touch,
    },
};

pub(crate) mod gpu;

pub(crate) const NAME: &str = "WL-1";

pub(crate) struct VirtualOutput {
    pub(crate) gpu: Option<gpu::Frames>,
    socket: PathBuf,
    pid: u32,
    input: mpsc::Sender<Touch>,
}

pub(super) enum Touch {
    Contact(u32, f64, f64),
    Up(u32),
    Frame,
    Reset,
}

// A killed compositor can leave a socket inode behind. labwc itself
// acquires the display lock and removes stale sockets.
fn connect(path: &std::path::Path) -> std::io::Result<Option<UnixStream>> {
    use std::io::ErrorKind;
    match UnixStream::connect(path) {
        Ok(conn) => Ok(Some(conn)),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) => {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

impl VirtualOutput {
    pub(crate) async fn start(touch: bool) -> Result<Arc<Self>> {
        ensure!(
            env::var_os("WAYLAND_SOCKET").is_none()
                && env::var("WAYLAND_DISPLAY").as_deref() == Ok("wayland-0"),
            "start virtual labwc in a private runtime directory with WAYLAND_DISPLAY=wayland-0"
        );
        let dir = PathBuf::from(env::var_os("XDG_RUNTIME_DIR").context("no XDG_RUNTIME_DIR")?);
        let socket = dir.join("wayland-0");
        ensure!(
            connect(&socket)?.is_none(),
            "refusing to use an existing Wayland display"
        );

        // Never run the login desktop's autostart in the remote session.
        let config = dir.join("labwc");
        std::fs::create_dir_all(&config)?;
        let mut display = Display::<Parent>::new()?;
        let mut handle = display.handle();
        handle.create_global::<Parent, wl_compositor::WlCompositor, _>(5, ());
        handle.create_global::<Parent, wl_shm::WlShm, _>(1, ());
        handle.create_global::<Parent, xdg_wm_base::XdgWmBase, _>(1, ());
        if touch {
            handle.create_global::<Parent, wl_seat::WlSeat, _>(7, ());
        }
        let gpu = (env::var("WLR_RENDERER").as_deref() == Ok("gles2")).then(|| {
            handle.create_global::<Parent, gpu::Global, _>(3, ());
            gpu::Frames::default()
        });
        let (server, client) = UnixStream::pair()?;
        let labwc = handle.insert_client(server, Arc::new(()))?;
        let mut child = Command::new("labwc");
        if gpu.is_some() {
            // A fullscreen wl_shm application may otherwise be scanned out
            // directly instead of being drawn into the linear GPU buffer.
            child.env("WLR_SCENE_DISABLE_DIRECT_SCANOUT", "1");
        }
        let mut child = child
            .arg("-C")
            .arg(config)
            .env_remove("DISPLAY")
            .env("WLR_BACKENDS", "wayland")
            .env("WLR_WL_OUTPUTS", "1")
            .env("WAYLAND_SOCKET", "0")
            .stdin(Stdio::from(OwnedFd::from(client)))
            .kill_on_drop(true)
            .spawn()
            .context("starting nested labwc")?;
        let pid = child.id().context("labwc exited at startup")?;
        let (input, rx) = mpsc::channel(64);
        let frames = gpu.clone();
        tokio::spawn(async move {
            tokio::select! {
                result = Parent::run(&mut display, labwc, rx, frames) => {
                    if let Err(e) = result {
                        tracing::error!("Nested Wayland display stopped: {e}");
                    }
                }
                status = child.wait() => tracing::warn!("Nested labwc exited: {status:?}"),
            }
        });
        let output = Arc::new(Self {
            gpu,
            socket,
            pid,
            input,
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while connect(&output.socket)?.is_none() {
                ensure!(
                    !output.input.is_closed(),
                    "labwc exited before opening its display"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            output.check_peer()
        })
        .await
        .context("waiting for nested labwc")??;
        Ok(output)
    }

    pub(super) fn check_peer(&self) -> Result<()> {
        let conn = UnixStream::connect(&self.socket)?;
        ensure!(
            !self.input.is_closed() && getsockopt(&conn, PeerCredentials)?.pid() as u32 == self.pid,
            "the Wayland display does not belong to the nested labwc"
        );
        Ok(())
    }

    pub(super) async fn send(&self, sample: Touch) -> Result<()> {
        self.input
            .send(sample)
            .await
            .map_err(|_| anyhow::anyhow!("labwc closed"))
    }

    pub(crate) async fn closed(&self) {
        self.input.closed().await;
    }
}

#[derive(Default)]
struct Parent {
    gpu: Option<gpu::Frames>,
    surface: Option<wl_surface::WlSurface>,
    shell: Option<xdg_surface::XdgSurface>,
    toplevel: Option<xdg_toplevel::XdgToplevel>,
    buffer: Option<wl_buffer::WlBuffer>,
    pending: Vec<wl_callback::WlCallback>,
    callbacks: Vec<wl_callback::WlCallback>,
    touch: Option<wl_touch::WlTouch>,
    active: BTreeSet<u32>,
    serial: u32,
}

impl Parent {
    async fn run(
        display: &mut Display<Self>,
        labwc: Client,
        mut input: mpsc::Receiver<Touch>,
        gpu: Option<gpu::Frames>,
    ) -> Result<()> {
        let owned = display.as_fd().try_clone_to_owned()?;
        // SAFETY: AsyncFd owns this duplicate for the entire registration.
        #[expect(
            unsafe_code,
            reason = "Tokio requires a stable descriptor for registration"
        )]
        let fd = unsafe { AsyncFd::register_with_interest(owned, tokio::io::Interest::READABLE) }
            .map_err(std::io::Error::from)?;
        let mut state = Self {
            gpu,
            ..Self::default()
        };
        let start = Instant::now();
        let mut refresh = tokio::time::interval(Duration::from_nanos(1_000_000_000 / 60));
        refresh.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut blocked = false;
        loop {
            let now = || start.elapsed().as_millis() as u32;
            tokio::select! {
                ready = fd.readable() => {
                    ready?.clear_ready();
                    display.dispatch_clients(&mut state)?;
                }
                event = input.recv() => {
                    let Some(event) = event else { break };
                    state.input(event, now());
                }
                _ = refresh.tick(), if blocked || !state.callbacks.is_empty() => {
                    for callback in state.callbacks.drain(..) {
                        callback.done(now());
                    }
                }
            }
            // flush_clients hides per-client errors. If labwc is waiting for
            // frame.done, it may send nothing else to wake us for a retry.
            blocked = match display.backend().flush(Some(labwc.id())) {
                Ok(()) => false,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => true,
                Err(e) => return Err(e.into()),
            };
        }
        Ok(())
    }

    fn input(&mut self, sample: Touch, time: u32) {
        let (Some(surface), Some(touch)) = (&self.surface, &self.touch) else {
            return;
        };
        self.serial = self.serial.wrapping_add(1);
        match sample {
            Touch::Contact(slot, x, y) => {
                // wlroots tracks at most 64 simultaneous contacts per Wayland seat.
                if self.active.len() == 64 && !self.active.contains(&slot) {
                    return;
                }
                if self.active.insert(slot) {
                    touch.down(self.serial, time, surface, slot as i32, x, y);
                } else {
                    touch.motion(time, slot as i32, x, y);
                }
            }
            Touch::Up(slot) => {
                if self.active.remove(&slot) {
                    touch.up(self.serial, time, slot as i32);
                }
            }
            Touch::Frame => touch.frame(),
            Touch::Reset => {
                for slot in std::mem::take(&mut self.active) {
                    touch.up(self.serial, time, slot as i32);
                    self.serial = self.serial.wrapping_add(1);
                }
                touch.frame();
            }
        }
    }
}

// Only the objects used by the wlroots Wayland backend are advertised.
macro_rules! global {
    ($ty:ty, $obj:ident, $bind:block) => {
        impl GlobalDispatch<$ty, ()> for Parent {
            fn bind(
                _: &mut Self,
                _: &DisplayHandle,
                _: &Client,
                resource: New<$ty>,
                _: &(),
                init: &mut DataInit<'_, Self>,
            ) {
                let $obj = init.init(resource, ());
                $bind
            }
        }
    };
}

global!(wl_compositor::WlCompositor, _compositor, {});
global!(xdg_wm_base::XdgWmBase, _wm, {});
global!(wl_shm::WlShm, shm, {
    shm.format(wl_shm::Format::Argb8888);
    shm.format(wl_shm::Format::Xrgb8888);
});
global!(wl_seat::WlSeat, seat, {
    if seat.version() >= 2 {
        seat.name("lamco".into());
    }
    seat.capabilities(wl_seat::Capability::Touch);
});

macro_rules! dispatch {
    ($ty:ty, |$state:ident, $request:ident, $init:ident| $body:block) => {
        impl Dispatch<$ty, ()> for Parent {
            fn request($state: &mut Self, _: &Client, _: &$ty, $request: <$ty as Resource>::Request,
                       _: &(), _: &DisplayHandle, $init: &mut DataInit<'_, Self>) $body
        }
    };
}

dispatch!(wl_callback::WlCallback, |_s, _r, _i| {});
dispatch!(wl_region::WlRegion, |_s, _r, _i| {});
dispatch!(wl_buffer::WlBuffer, |_s, _r, _i| {});
dispatch!(wl_touch::WlTouch, |_s, _r, _i| {});
dispatch!(xdg_toplevel::XdgToplevel, |_s, _r, _i| {});

dispatch!(wl_seat::WlSeat, |state, request, init| {
    if let wl_seat::Request::GetTouch { id } = request {
        state.touch = Some(init.init(id, ()));
    }
});

dispatch!(wl_shm::WlShm, |_state, request, init| {
    if let wl_shm::Request::CreatePool { id, .. } = request {
        init.init(id, ());
    }
});

dispatch!(wl_shm_pool::WlShmPool, |_state, request, init| {
    if let wl_shm_pool::Request::CreateBuffer { id, .. } = request {
        init.init(id, ());
    }
});

dispatch!(wl_compositor::WlCompositor, |_state, request, init| {
    match request {
        wl_compositor::Request::CreateSurface { id } => {
            init.init(id, ());
        }
        wl_compositor::Request::CreateRegion { id } => {
            init.init(id, ());
        }
        _ => {}
    }
});

dispatch!(xdg_wm_base::XdgWmBase, |state, request, init| {
    if let xdg_wm_base::Request::GetXdgSurface { id, surface } = request {
        state.surface = Some(surface);
        state.shell = Some(init.init(id, ()));
    }
});

dispatch!(xdg_surface::XdgSurface, |state, request, init| {
    if let xdg_surface::Request::GetToplevel { id } = request {
        state.toplevel = Some(init.init(id, ()));
    }
});

dispatch!(wl_surface::WlSurface, |state, request, init| {
    match request {
        wl_surface::Request::Attach { buffer, .. } => state.buffer = buffer,
        wl_surface::Request::Frame { callback } => {
            state.pending.push(init.init(callback, ()));
        }
        wl_surface::Request::Commit => {
            state.callbacks.append(&mut state.pending);
            // Let the child choose its initial mode. Further changes use
            // the same output-management path as a physical wlroots head.
            if let (Some(top), Some(shell)) = (state.toplevel.take(), state.shell.take()) {
                top.configure(0, 0, Vec::new());
                state.serial = state.serial.wrapping_add(1);
                shell.configure(state.serial);
            }
            if let Some(buffer) = state.buffer.take() {
                if let Some(gpu) = &state.gpu {
                    gpu.submit(buffer);
                } else {
                    buffer.release();
                }
            }
        }
        _ => {}
    }
});

#[cfg(test)]
mod tests {
    use super::{Display, Parent, Touch, UnixStream, connect};
    use std::{os::unix::net::UnixListener, sync::Arc};

    #[test]
    fn a_stale_socket_is_not_a_running_desktop() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let socket = dir.path().join("wayland-0");
        let listener = UnixListener::bind(&socket)?;
        assert!(connect(&socket)?.is_some());
        drop(listener);
        assert!(socket.exists());
        assert!(connect(&socket)?.is_none());
        Ok(())
    }

    #[test]
    fn disconnect_releases_all_contacts_before_the_next_client() -> anyhow::Result<()> {
        let display = Display::<Parent>::new()?;
        let mut handle = display.handle();
        let (server, _peer) = UnixStream::pair()?;
        let client = handle.insert_client(server, Arc::new(()))?;
        let mut seat = Parent {
            surface: Some(client.create_resource::<_, _, Parent>(&handle, 1, ())?),
            touch: Some(client.create_resource::<_, _, Parent>(&handle, 1, ())?),
            ..Parent::default()
        };
        for slot in 64..=128 {
            seat.input(Touch::Contact(slot, 200., 100.), 1);
        }
        assert_eq!(seat.active.len(), 64);
        assert!(!seat.active.contains(&128));
        seat.input(Touch::Up(64), 2);
        seat.input(Touch::Contact(128, 200., 100.), 3);
        assert!(seat.active.contains(&128));
        seat.input(Touch::Reset, 4);
        assert!(seat.active.is_empty());
        seat.input(Touch::Contact(128, 100., 200.), 5);
        assert_eq!(seat.active.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn a_blocked_frame_callback_is_flushed_without_more_requests() -> anyhow::Result<()> {
        use std::{io::ErrorKind, time::Duration};
        use tokio::{io::AsyncReadExt, sync::mpsc};
        use wayland_server::protocol::wl_callback::WlCallback;

        let mut display = Display::<Parent>::new()?;
        let mut handle = display.handle();
        let (server, peer) = UnixStream::pair()?;
        server.set_nonblocking(true)?;
        let labwc = handle.insert_client(server, Arc::new(()))?;

        // Leave the last callback in the Wayland buffer behind a full socket.
        let mut count = 0u32;
        loop {
            count += 1;
            anyhow::ensure!(count <= 65_536, "socket never reported backpressure");
            let callback: WlCallback = labwc.create_resource::<_, _, Parent>(&handle, 1, ())?;
            callback.done(count);
            match display.backend().flush(Some(labwc.id())) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) => return Err(e.into()),
            }
        }

        peer.set_nonblocking(true)?;
        let mut reader = tokio::net::UnixStream::from_std(peer)?;
        let (tx, rx) = mpsc::channel(1);
        tx.try_send(Touch::Frame)?;
        // Poll the display once before the peer starts draining. Each done
        // event has an eight-byte header and a four-byte timestamp.
        let mut data = vec![0; count as usize * 12];
        tokio::select! {
            biased;
            result = Parent::run(&mut display, labwc, rx, None) => anyhow::bail!("display stopped: {result:?}"),
            result = tokio::time::timeout(Duration::from_secs(1), reader.read_exact(&mut data)) => {
                result??;
                assert!(data.ends_with(&count.to_ne_bytes()));
            }
        }
        Ok(())
    }
}
