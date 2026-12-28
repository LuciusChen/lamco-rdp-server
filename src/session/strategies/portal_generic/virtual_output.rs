//! A separate Wayland connection owns the output. Losing either end drops it.
use anyhow::{Context, Result, ensure};
use wayland_client::{Connection, Dispatch, globals, protocol::wl_registry};

use self::protocol::lamco_output_v1::LamcoOutputV1;

pub(crate) const NAME: &str = "LAMCO-1";

#[expect(
    unreachable_pub,
    reason = "wayland-scanner emits public protocol bindings"
)]
mod protocol {
    use wayland_client;
    pub mod __interfaces {
        wayland_scanner::generate_interfaces!("contrib/labwc/lamco-output-v1.xml");
    }
    use self::__interfaces::LAMCO_OUTPUT_V1_INTERFACE;
    wayland_scanner::generate_client_code!("contrib/labwc/lamco-output-v1.xml");
}

struct State;
impl Dispatch<wl_registry::WlRegistry, globals::GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &globals::GlobalListContents,
        _: &Connection,
        _: &wayland_client::QueueHandle<Self>,
    ) {
    }
}
wayland_client::delegate_noop!(State: ignore LamcoOutputV1);

pub(super) struct VirtualOutput {
    conn: Connection,
    pub(super) output: LamcoOutputV1,
}

impl VirtualOutput {
    pub(super) fn acquire(touch: bool) -> Result<Self> {
        let conn = Connection::connect_to_env()?;
        let (globals, queue) = globals::registry_queue_init::<State>(&conn)?;
        let output: LamcoOutputV1 = globals
            .bind(&queue.handle(), 1..=1, ())
            .context("labwc has no remote output extension")?;
        output.acquire(u32::from(touch));
        // Enumerate capture sources only after labwc advertises our wl_output.
        conn.roundtrip().context("labwc could not create LAMCO-1")?;
        Ok(Self { conn, output })
    }

    pub(super) fn flush(&self) -> Result<()> {
        self.conn.flush().context("sending input to labwc")
    }
}

impl Drop for VirtualOutput {
    fn drop(&mut self) {
        self.output.destroy();
        let _ = self.conn.flush();
    }
}

pub(super) fn position(x: f64, y: f64, width: u32, height: u32) -> Result<(u32, u32)> {
    ensure!(
        width > 0 && height > 0 && x.is_finite() && y.is_finite(),
        "invalid output position"
    );
    let unit =
        |value: f64, extent: u32| (value * 65536.0 / f64::from(extent)).clamp(0.0, 65535.0) as u32;
    Ok((unit(x, width), unit(y, height)))
}

#[cfg(test)]
mod tests {
    use super::position;

    #[test]
    fn remaps_after_rotation_and_keeps_edges_on_the_output() {
        assert_eq!(position(960., 540., 1920, 1080).unwrap(), (32768, 32768));
        assert_eq!(position(540., 960., 1080, 1920).unwrap(), (32768, 32768));
        assert_eq!(position(-1., 1920., 1080, 1920).unwrap(), (0, 65535));
        assert!(position(0., 0., 0, 0).is_err());
    }
}
