//! The only client is wlroots' Wayland backend. It requests a v3 linear
//! buffer via create, one plane, and never uses an implicit modifier.
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use lamco_encoder_engine::{
    DmabufDesc, DmabufPlane,
    frame::{FOURCC_ARGB8888, FOURCC_XRGB8888},
};
use wayland_protocols::wp::linux_dmabuf::zv1::server::{
    zwp_linux_buffer_params_v1 as params, zwp_linux_dmabuf_v1 as dmabuf,
};
use wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
    protocol::wl_buffer::WlBuffer,
};

use super::Parent;
pub(super) type Global = dmabuf::ZwpLinuxDmabufV1;

#[derive(Clone, Default)]
pub(crate) struct Frames {
    current: Arc<Mutex<Option<Arc<Picture>>>>,
    mapped: Arc<Mutex<Option<Arc<Picture>>>>,
}

pub(crate) struct Picture {
    pub(crate) desc: DmabufDesc,
    buffer: WlBuffer,
    pub(crate) pts: Duration,
}

impl Drop for Picture {
    fn drop(&mut self) {
        // The GPU import and software readback have both finished.
        self.buffer.release();
    }
}

impl Frames {
    pub(super) fn submit(&self, buffer: WlBuffer) {
        let Some(desc) = buffer.data::<DmabufDesc>().cloned() else {
            buffer.release();
            return;
        };
        let Ok(now) = nix::time::clock_gettime(nix::time::ClockId::CLOCK_MONOTONIC) else {
            buffer.release();
            return;
        };
        *self
            .current
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::new(Picture {
            desc,
            buffer,
            pts: now.into(),
        }));
    }
    pub(crate) fn latest(&self) -> Option<Arc<Picture>> {
        self.current
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl GlobalDispatch<Global, ()> for Parent {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        global: New<Global>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        let dma = init.init(global, ());
        for fourcc in [FOURCC_XRGB8888, FOURCC_ARGB8888] {
            dma.modifier(fourcc, 0, 0);
        }
    }
}

type Params = params::ZwpLinuxBufferParamsV1;
type Plane = Mutex<Option<DmabufPlane>>;

impl Dispatch<Global, ()> for Parent {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &Global,
        request: dmabuf::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        if let dmabuf::Request::CreateParams { params_id } = request {
            init.init(params_id, Plane::default());
        }
    }
}
impl Dispatch<WlBuffer, DmabufDesc> for Parent {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &WlBuffer,
        _: <WlBuffer as Resource>::Request,
        _: &DmabufDesc,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
    }
}
impl Dispatch<Params, Plane> for Parent {
    fn request(
        _: &mut Self,
        client: &Client,
        params: &Params,
        request: params::Request,
        data: &Plane,
        handle: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        match request {
            params::Request::Add {
                fd,
                plane_idx: 0,
                offset,
                stride,
                modifier_hi: 0,
                modifier_lo: 0,
            } => {
                *data
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(DmabufPlane {
                    fd: Arc::new(fd),
                    offset,
                    stride,
                });
            }
            params::Request::Create {
                width,
                height,
                format,
                flags,
            } => {
                let Some(plane) = data
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
                else {
                    params.failed();
                    return;
                };
                if !matches!(format, FOURCC_XRGB8888 | FOURCC_ARGB8888)
                    || width <= 0
                    || height <= 0
                    || plane.stride < (width as u32).saturating_mul(4)
                    || flags != wayland_server::WEnum::Value(params::Flags::empty())
                {
                    params.failed();
                    return;
                }
                let desc = DmabufDesc::single_plane(
                    plane.fd,
                    format,
                    width as u32,
                    height as u32,
                    plane.stride,
                    plane.offset,
                );
                match client.create_resource::<WlBuffer, _, Self>(handle, 1, desc) {
                    Ok(buffer) => params.created(&buffer),
                    Err(_) => params.failed(),
                }
            }
            _ => {}
        }
    }
}

impl Frames {
    /// The existing damage detector and ClearCodec router need CPU pixels.
    /// Use the same commit for that readback and VA-API, even if a newer
    /// buffer arrives between planning and encoding.
    pub(crate) fn picture(&self, pts: u64) -> Option<Arc<Picture>> {
        self.mapped
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .filter(|p| p.pts.as_nanos() == u128::from(pts))
            .cloned()
    }

    pub(crate) fn capture(
        &self,
        fps: u32,
        monitor: u32,
    ) -> std::sync::mpsc::Receiver<lamco_pipewire::frame::RawFrameData> {
        use std::time::Instant;
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let source = self.clone();
        std::thread::spawn(move || {
            let frame_time = Duration::from_secs_f64(1.0 / f64::from(fps.max(1)));
            let mut previous = None;
            let mut last = Instant::now();
            let mut next = Instant::now();
            loop {
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
                next = Instant::now() + frame_time;
                let Some(pic) = source.latest() else { continue };
                if Some(pic.pts) == previous && last.elapsed() < Duration::from_millis(250) {
                    continue;
                }
                let pixels = match lamco_encoder_engine::map::read_linear(&pic.desc) {
                    Ok(p) => p,
                    Err(e) => {
                        tracing::warn!("GPU readback failed: {e}");
                        break;
                    }
                };
                let mut raw = lamco_pipewire::frame::RawFrameData::new(pixels.data);
                raw.width = Some(pixels.width);
                raw.height = Some(pixels.height);
                raw.stride = Some(pixels.stride);
                raw.presentation_time = Some(pic.pts);
                raw.monitor_index = Some(monitor);
                previous = Some(pic.pts);
                last = Instant::now();
                *source
                    .mapped
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(pic);
                if tx.send(raw).is_err() {
                    break;
                }
            }
        });
        rx
    }
}
