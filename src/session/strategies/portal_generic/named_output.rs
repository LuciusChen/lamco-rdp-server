//! Capture one labwc headless output on the existing desktop. The capture
//! backend sees only that output. The pointer still spans the whole layout.

use std::sync::{Arc, Mutex, Weak};

use super::PortalGenericSessionWithStop;

use anyhow::{Context, Result, ensure};
use xdg_desktop_portal_generic::{
    ButtonState, InputEvent, PointerEvent, types::SourceInfo, wayland::SharedWaylandState,
};

/// A new client has to move and click on its own output before typing.
/// Serialize deactivation with the last injection before local input resumes.
#[derive(Default)]
pub(crate) struct SeatGate {
    state: parking_lot::Mutex<SeatState>,
    session: parking_lot::Mutex<Weak<PortalGenericSessionWithStop>>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum SeatState {
    #[default]
    Inactive,
    Ready,
    Moved,
    Clicked,
}

impl SeatGate {
    pub(crate) fn activate(&self) -> Result<()> {
        let mut state = self.state.lock();
        let session = self
            .session
            .lock()
            .upgrade()
            .context("labwc capture closed")?;
        {
            let handle = &session.handle;
            let mut backend = handle
                .input_backend
                .lock()
                .map_err(|_| anyhow::anyhow!("input lock poisoned"))?;
            backend.create_context(&handle.session_id, super::input_devices())?;
        }
        *state = SeatState::Ready;
        Ok(())
    }

    pub(crate) fn deactivate(&self) {
        let mut state = self.state.lock();
        if *state == SeatState::Inactive {
            return;
        }
        *state = SeatState::Inactive;
        // Capture outlives a mobile connection. Destroy its virtual devices
        // before returning the seat, even if a key or button was held.
        if let Some(session) = self.session.lock().upgrade() {
            let handle = &session.handle;
            if let Ok(mut backend) = handle.input_backend.lock()
                && let Err(e) = backend.destroy_context(&handle.session_id)
            {
                tracing::warn!("Closing labwc input: {e}");
            }
        }
    }

    pub(crate) fn is_ready(&self) -> bool {
        *self.state.lock() != SeatState::Inactive
    }
}

pub(super) struct NamedOutput {
    id: u32,
    gate: Arc<SeatGate>,
    layout: Arc<Mutex<SharedWaylandState>>,
}

impl NamedOutput {
    pub(super) fn bind(&self, session: &Arc<PortalGenericSessionWithStop>) {
        *self.gate.session.lock() = Arc::downgrade(session);
    }

    pub(super) fn select(
        sources: &mut Vec<SourceInfo>,
        name: &str,
        gate: Arc<SeatGate>,
        layout: Arc<Mutex<SharedWaylandState>>,
    ) -> Result<Self> {
        sources.retain(|source| source.name == name);
        let [source] = sources.as_slice() else {
            anyhow::bail!("expected one labwc output named {name:?}");
        };
        // labwc renames the wlroots headless output but keeps its description.
        ensure!(
            source
                .description
                .strip_prefix("Headless output ")
                .is_some_and(|n| n.parse::<u32>().is_ok()),
            "{name} is not a labwc headless output"
        );
        Ok(Self {
            id: source.id,
            gate,
            layout,
        })
    }

    pub(super) fn forward(
        &self,
        mut event: InputEvent,
        send: impl FnOnce(InputEvent) -> Result<()>,
    ) -> Result<()> {
        use SeatState::{Clicked, Inactive, Moved, Ready};

        let mut state = self.gate.state.lock();
        let next = match (*state, &event) {
            (Ready, InputEvent::Pointer(PointerEvent::MotionAbsolute { .. })) => Moved,
            (Inactive | Ready, _) | (Moved, InputEvent::Keyboard(_)) => return Ok(()),
            (
                Moved,
                InputEvent::Pointer(PointerEvent::Button {
                    state: ButtonState::Pressed,
                    ..
                }),
            ) => Clicked,
            _ => *state,
        };
        self.prepare_input(&mut event)?;
        send(event)?;
        *state = next;
        Ok(())
    }

    fn prepare_input(&self, event: &mut InputEvent) -> Result<()> {
        let state = self
            .layout
            .lock()
            .map_err(|_| anyhow::anyhow!("output layout unavailable"))?;
        let target = state
            .sources
            .iter()
            .find(|s| s.id == self.id)
            .context("captured labwc output disappeared")?;
        if let InputEvent::Pointer(PointerEvent::MotionAbsolute {
            x,
            y,
            x_extent,
            y_extent,
            ..
        }) = event
        {
            // wlr-virtual-pointer addresses the entire desktop. Project from
            // frame pixels onto its live logical layout, including hidden heads.
            *x = layout_coordinate(&state.sources, target, *x, *x_extent, |s| (s.x, s.width))?;
            *y = layout_coordinate(&state.sources, target, *y, *y_extent, |s| (s.y, s.height))?;
            // An extent of zero tells the backend these are already normalized.
            *x_extent = 0;
            *y_extent = 0;
        }
        Ok(())
    }
}

fn layout_coordinate(
    sources: &[SourceInfo],
    target: &SourceInfo,
    pixel: f64,
    extent: u32,
    axis: impl Fn(&SourceInfo) -> (i32, u32),
) -> Result<f64> {
    ensure!(extent > 0 && pixel.is_finite(), "invalid pointer position");
    let logical = |s: &SourceInfo| {
        let (origin, size) = axis(s);
        (f64::from(origin), f64::from(size / s.scale.max(1) as u32))
    };
    let (start, size) = logical(target);
    let (mut left, mut right) = (start, start + size);
    for source in sources {
        let (pos, len) = logical(source);
        left = left.min(pos);
        right = right.max(pos + len);
    }
    let span = right - left;
    // The wlr backend truncates to units of 1/10000. Keep edge clicks
    // inside this output even when it starts between two such units.
    let inset = (span / 10_000.0).max(0.5);
    ensure!(size >= 2.0 * inset, "invalid output geometry");
    let local = (pixel / f64::from(extent) * size).clamp(inset, size - inset);
    Ok((start - left + local) / span)
}

#[cfg(test)]
mod tests {
    use super::*;
    use xdg_desktop_portal_generic::{KeyState, KeyboardEvent, types::SourceType};

    fn outputs() -> Vec<SourceInfo> {
        let local = SourceInfo {
            id: 1,
            name: "eDP-1".into(),
            description: "Built-in Display".into(),
            width: 3072,
            height: 1920,
            refresh_rate: 120_000,
            x: -1536,
            y: 0,
            scale: 2,
            source_type: SourceType::Monitor,
        };
        let remote = SourceInfo {
            id: 2,
            name: "Ferry".into(),
            description: "Headless output 3".into(),
            width: 1280,
            height: 720,
            x: 0,
            scale: 1,
            ..local.clone()
        };
        vec![local, remote]
    }

    fn select_output(sources: &mut Vec<SourceInfo>, name: &str) -> Result<NamedOutput> {
        let layout = SharedWaylandState {
            sources: sources.clone(),
            ..Default::default()
        };
        NamedOutput::select(sources, name, Arc::default(), Arc::new(Mutex::new(layout)))
    }

    #[test]
    fn named_capture_never_falls_back_to_a_physical_output() {
        assert!(select_output(&mut outputs(), "missing").is_err());
        assert!(select_output(&mut outputs(), "eDP-1").is_err());
        let mut sources = outputs();
        assert_eq!(select_output(&mut sources, "Ferry").unwrap().id, 2);
        assert_eq!(sources.len(), 1);
        sources.push(sources[0].clone());
        assert!(select_output(&mut sources, "Ferry").is_err());
    }

    fn motion() -> InputEvent {
        InputEvent::Pointer(PointerEvent::MotionAbsolute {
            x: 960.0,
            y: 480.0,
            x_extent: 1280,
            y_extent: 720,
            stream: 8,
            time_usec: 0,
        })
    }

    #[test]
    fn named_pointer_follows_scale_and_rotation_and_stops_on_unplug() {
        let output = select_output(&mut outputs(), "Ferry").unwrap();
        for (width, height, scale) in [(1280, 720, 1), (720, 1280, 2)] {
            {
                let mut state = output.layout.lock().unwrap();
                let target = &mut state.sources[1];
                (target.width, target.height, target.scale) = (width, height, scale);
            }
            let mut event = motion();
            output.prepare_input(&mut event).unwrap();
            let InputEvent::Pointer(PointerEvent::MotionAbsolute {
                x,
                y,
                x_extent,
                y_extent,
                ..
            }) = event
            else {
                panic!()
            };
            let logical_width = f64::from(width) / f64::from(scale);
            assert_eq!((x_extent, y_extent), (0, 0));
            assert!((x * (1536.0 + logical_width) - 1536.0 - 0.75 * logical_width).abs() < 1e-6);
            assert!((y * 960.0 - f64::from(height) / f64::from(scale) * 2.0 / 3.0).abs() < 1e-6);
        }
        output.layout.lock().unwrap().sources[1].id = 3;
        assert!(output.prepare_input(&mut motion()).is_err());
    }

    #[test]
    fn left_edge_stays_on_the_named_output_after_wire_rounding() {
        let sources = outputs();
        let x = layout_coordinate(&sources, &sources[1], 0.0, 1280, |s| (s.x, s.width)).unwrap();
        assert!((x * 10_000.0).floor() / 10_000.0 * 2816.0 >= 1536.0);
    }

    #[test]
    fn every_connection_must_move_and_click_before_typing() {
        let output = select_output(&mut outputs(), "Ferry").unwrap();
        let key = InputEvent::Keyboard(KeyboardEvent {
            keycode: 30,
            state: KeyState::Pressed,
            time_usec: 0,
        });
        let click = InputEvent::Pointer(PointerEvent::Button {
            button: 272,
            state: ButtonState::Pressed,
            time_usec: 0,
        });
        for _ in 0..2 {
            output.forward(motion(), |_| panic!()).unwrap();
            *output.gate.state.lock() = SeatState::Ready;
            output.forward(click.clone(), |_| panic!()).unwrap();
            output.forward(key.clone(), |_| panic!()).unwrap();
            output.forward(motion(), |_| Ok(())).unwrap();
            assert!(
                output
                    .forward(click.clone(), |_| anyhow::bail!("failed click"))
                    .is_err()
            );
            output.forward(key.clone(), |_| panic!()).unwrap();
            output.forward(click.clone(), |_| Ok(())).unwrap();
            let mut typed = false;
            output
                .forward(key.clone(), |_| {
                    typed = true;
                    Ok(())
                })
                .unwrap();
            assert!(typed);
            output.gate.deactivate();
            output.forward(key.clone(), |_| panic!()).unwrap();
        }
    }
}
