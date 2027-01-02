//! RDP Input Handler Implementation
//!
//! Implements the IronRDP `RdpServerInputHandler` trait to forward input events
//! from RDP clients to the Wayland compositor via Portal RemoteDesktop API.
//!
//! # Overview
//!
//! This module bridges the synchronous IronRDP input event callbacks with the
//! asynchronous Portal API, providing complete keyboard and mouse input forwarding
//! with full scancode translation, modifier tracking, and coordinate transformation.
//!
//! # Architecture
//!
//! ```text
//! RDP Client                    WrdInputHandler                 Wayland
//! ━━━━━━━━━━                    ━━━━━━━━━━━━━━━                 ━━━━━━━
//!
//! Keyboard Event ─────────────> KeyboardEvent
//!   scancode=0x1E                     │
//!   pressed=true                      ├─> KeyboardHandler
//!                                     │     └─> Scancode translation
//!                                     │         (0x1E → evdev KEY_A)
//!                                     │
//!                                     ├─> Portal API
//!                                     │     └─> notify_keyboard_keycode()
//!                                     │
//!                                     └─────────────────────────> Input Stack
//!                                                                   └─> Key Press
//!
//! Mouse Event ────────────────> MouseEvent::Move
//!   x=960, y=540                     │
//!                                    ├─> CoordinateTransformer
//!                                    │     └─> RDP coords → Wayland coords
//!                                    │
//!                                    ├─> Portal API
//!                                    │     └─> notify_pointer_motion_absolute()
//!                                    │
//!                                    └─────────────────────────> Input Stack
//!                                                                  └─> Mouse Move
//! ```
//!
//! # Async/Sync Bridging
//!
//! IronRDP's `RdpServerInputHandler` trait has synchronous methods (`fn`, not `async fn`),
//! but Portal API calls are asynchronous. We bridge this gap by:
//!
//! 1. Trait method called synchronously by IronRDP
//! 2. Clone Arc references to shared state
//! 3. Spawn `tokio::spawn()` async task
//! 4. Task performs async Portal API calls
//! 5. Fire-and-forget (RDP doesn't expect acknowledgment for input events)
//!
//! This pattern ensures the synchronous trait method returns immediately while
//! Portal operations proceed asynchronously without blocking.
//!
//! # Example
//!
//! ```ignore
//! use lamco_rdp_server::server::WrdInputHandler;
//! use lamco_rdp_server::portal::RemoteDesktopManager;
//! use lamco_rdp_server::input::MonitorInfo;
//! use std::sync::Arc;
//!
//! let portal = Arc::new(RemoteDesktopManager::new(/* ... */).await?);
//! let session = portal.create_session().await?;
//! let monitors = vec![/* MonitorInfo instances */];
//!
//! let handler = WrdInputHandler::new(portal, session, monitors)?;
//!
//! // Handler is now ready to receive input events from IronRDP
//! // Events are automatically forwarded to Wayland via Portal
//! ```

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use ironrdp_server::{
    KeyboardEvent as IronKeyboardEvent, MouseButton as IronMouseButton,
    MouseEvent as IronMouseEvent, RdpServerInputHandler, TouchContactFlags as IronTouchFlags,
    TouchEventPdu,
};
use lamco_rdp_input::keycodes::KEY_LEFTSHIFT;
use tokio::sync::{Mutex, mpsc};
use tracing::{debug, error, info, trace, warn};

use super::pipeline_decisions;
use crate::input::{
    CoordinateTransformer, InputError, KeyboardHandler, MonitorInfo, MouseButton, MouseHandler,
    TouchContactFlags, TouchEvent as LamcoTouchEvent, TouchHandler,
};

/// AINPUT wheel values are RDP wheel units scaled by this (16.16 fixed point).
const AINPUT_WHEEL_SCALE: i32 = 0x10000;

// AINPUT reports wheel units in 16.16 format. On wlroots one notch
// spans 15 logical pixels. Carry fractions smaller than wl_fixed_t
// between samples so a slow gesture travels as far as a fast one.
#[derive(Default)]
struct ScrollRemainder {
    x: i32,
    y: i32,
}

impl ScrollRemainder {
    fn sample(&mut self, x: i32, y: i32) -> (f64, f64) {
        fn axis(value: i32, remainder: &mut i32) -> f64 {
            const STEP: i64 = 2048; // 65536 * (120 / 15) / 256
            let sum = i64::from(value) + i64::from(*remainder);
            *remainder = (sum % STEP) as i32;
            (sum / STEP) as f64 / 256.0
        }
        (axis(x, &mut self.x), -axis(y, &mut self.y))
    }
}

/// Map a Unicode code point to an evdev keycode and whether Shift is needed.
/// Covers printable ASCII (0x20-0x7E) on US QWERTY layout.
fn unicode_to_evdev(cp: u16) -> Option<(u32, bool)> {
    // evdev keycodes from lamco-rdp-input::mapper::keycodes
    const KEY_SPACE: u32 = 57;
    const KEY_1: u32 = 2;
    const KEY_2: u32 = 3;
    const KEY_3: u32 = 4;
    const KEY_4: u32 = 5;
    const KEY_5: u32 = 6;
    const KEY_6: u32 = 7;
    const KEY_7: u32 = 8;
    const KEY_8: u32 = 9;
    const KEY_9: u32 = 10;
    const KEY_0: u32 = 11;
    const KEY_MINUS: u32 = 12;
    const KEY_EQUAL: u32 = 13;
    const KEY_TAB: u32 = 15;
    const KEY_Q: u32 = 16;
    const KEY_W: u32 = 17;
    const KEY_E: u32 = 18;
    const KEY_R: u32 = 19;
    const KEY_T: u32 = 20;
    const KEY_Y: u32 = 21;
    const KEY_U: u32 = 22;
    const KEY_I: u32 = 23;
    const KEY_O: u32 = 24;
    const KEY_P: u32 = 25;
    const KEY_LEFTBRACE: u32 = 26;
    const KEY_RIGHTBRACE: u32 = 27;
    const KEY_ENTER: u32 = 28;
    const KEY_A: u32 = 30;
    const KEY_S: u32 = 31;
    const KEY_D: u32 = 32;
    const KEY_F: u32 = 33;
    const KEY_G: u32 = 34;
    const KEY_H: u32 = 35;
    const KEY_J: u32 = 36;
    const KEY_K: u32 = 37;
    const KEY_L: u32 = 38;
    const KEY_SEMICOLON: u32 = 39;
    const KEY_APOSTROPHE: u32 = 40;
    const KEY_GRAVE: u32 = 41;
    const KEY_BACKSLASH: u32 = 43;
    const KEY_Z: u32 = 44;
    const KEY_X: u32 = 45;
    const KEY_C: u32 = 46;
    const KEY_V: u32 = 47;
    const KEY_B: u32 = 48;
    const KEY_N: u32 = 49;
    const KEY_M: u32 = 50;
    const KEY_COMMA: u32 = 51;
    const KEY_DOT: u32 = 52;
    const KEY_SLASH: u32 = 53;

    // (evdev_keycode, needs_shift)
    match cp {
        // Whitespace
        0x20 => Some((KEY_SPACE, false)),        // ' '
        0x09 => Some((KEY_TAB, false)),          // Tab
        0x0A | 0x0D => Some((KEY_ENTER, false)), // Newline / CR

        // Digits
        0x30 => Some((KEY_0, false)), // '0'
        0x31 => Some((KEY_1, false)), // '1'
        0x32 => Some((KEY_2, false)), // '2'
        0x33 => Some((KEY_3, false)), // '3'
        0x34 => Some((KEY_4, false)), // '4'
        0x35 => Some((KEY_5, false)), // '5'
        0x36 => Some((KEY_6, false)), // '6'
        0x37 => Some((KEY_7, false)), // '7'
        0x38 => Some((KEY_8, false)), // '8'
        0x39 => Some((KEY_9, false)), // '9'

        // Lowercase letters
        0x61 => Some((KEY_A, false)), // 'a'
        0x62 => Some((KEY_B, false)),
        0x63 => Some((KEY_C, false)),
        0x64 => Some((KEY_D, false)),
        0x65 => Some((KEY_E, false)),
        0x66 => Some((KEY_F, false)),
        0x67 => Some((KEY_G, false)),
        0x68 => Some((KEY_H, false)),
        0x69 => Some((KEY_I, false)),
        0x6A => Some((KEY_J, false)),
        0x6B => Some((KEY_K, false)),
        0x6C => Some((KEY_L, false)),
        0x6D => Some((KEY_M, false)),
        0x6E => Some((KEY_N, false)),
        0x6F => Some((KEY_O, false)),
        0x70 => Some((KEY_P, false)),
        0x71 => Some((KEY_Q, false)),
        0x72 => Some((KEY_R, false)),
        0x73 => Some((KEY_S, false)),
        0x74 => Some((KEY_T, false)),
        0x75 => Some((KEY_U, false)),
        0x76 => Some((KEY_V, false)),
        0x77 => Some((KEY_W, false)),
        0x78 => Some((KEY_X, false)),
        0x79 => Some((KEY_Y, false)),
        0x7A => Some((KEY_Z, false)), // 'z'

        // Uppercase letters (same keys, with Shift)
        0x41 => Some((KEY_A, true)), // 'A'
        0x42 => Some((KEY_B, true)),
        0x43 => Some((KEY_C, true)),
        0x44 => Some((KEY_D, true)),
        0x45 => Some((KEY_E, true)),
        0x46 => Some((KEY_F, true)),
        0x47 => Some((KEY_G, true)),
        0x48 => Some((KEY_H, true)),
        0x49 => Some((KEY_I, true)),
        0x4A => Some((KEY_J, true)),
        0x4B => Some((KEY_K, true)),
        0x4C => Some((KEY_L, true)),
        0x4D => Some((KEY_M, true)),
        0x4E => Some((KEY_N, true)),
        0x4F => Some((KEY_O, true)),
        0x50 => Some((KEY_P, true)),
        0x51 => Some((KEY_Q, true)),
        0x52 => Some((KEY_R, true)),
        0x53 => Some((KEY_S, true)),
        0x54 => Some((KEY_T, true)),
        0x55 => Some((KEY_U, true)),
        0x56 => Some((KEY_V, true)),
        0x57 => Some((KEY_W, true)),
        0x58 => Some((KEY_X, true)),
        0x59 => Some((KEY_Y, true)),
        0x5A => Some((KEY_Z, true)), // 'Z'

        // Symbols (unshifted)
        0x2D => Some((KEY_MINUS, false)),      // '-'
        0x3D => Some((KEY_EQUAL, false)),      // '='
        0x5B => Some((KEY_LEFTBRACE, false)),  // '['
        0x5D => Some((KEY_RIGHTBRACE, false)), // ']'
        0x5C => Some((KEY_BACKSLASH, false)),  // '\'
        0x3B => Some((KEY_SEMICOLON, false)),  // ';'
        0x27 => Some((KEY_APOSTROPHE, false)), // '\''
        0x60 => Some((KEY_GRAVE, false)),      // '`'
        0x2C => Some((KEY_COMMA, false)),      // ','
        0x2E => Some((KEY_DOT, false)),        // '.'
        0x2F => Some((KEY_SLASH, false)),      // '/'

        // Symbols (shifted)
        0x21 => Some((KEY_1, true)),          // '!'
        0x40 => Some((KEY_2, true)),          // '@'
        0x23 => Some((KEY_3, true)),          // '#'
        0x24 => Some((KEY_4, true)),          // '$'
        0x25 => Some((KEY_5, true)),          // '%'
        0x5E => Some((KEY_6, true)),          // '^'
        0x26 => Some((KEY_7, true)),          // '&'
        0x2A => Some((KEY_8, true)),          // '*'
        0x28 => Some((KEY_9, true)),          // '('
        0x29 => Some((KEY_0, true)),          // ')'
        0x5F => Some((KEY_MINUS, true)),      // '_'
        0x2B => Some((KEY_EQUAL, true)),      // '+'
        0x7B => Some((KEY_LEFTBRACE, true)),  // '{'
        0x7D => Some((KEY_RIGHTBRACE, true)), // '}'
        0x7C => Some((KEY_BACKSLASH, true)),  // '|'
        0x3A => Some((KEY_SEMICOLON, true)),  // ':'
        0x22 => Some((KEY_APOSTROPHE, true)), // '"'
        0x7E => Some((KEY_GRAVE, true)),      // '~'
        0x3C => Some((KEY_COMMA, true)),      // '<'
        0x3E => Some((KEY_DOT, true)),        // '>'
        0x3F => Some((KEY_SLASH, true)),      // '?'

        _ => None,
    }
}

fn input_injection_err(e: impl std::fmt::Display) -> InputError {
    InputError::PortalError(format!("Input injection error: {e}"))
}

/// The output a position on the stream canvas falls on, and the position within
/// that output: what every session strategy takes with a stream id. A position
/// the canvas cannot place stays on the stream the handler was given.
fn locate_on_output(
    transformer: &CoordinateTransformer,
    fallback_stream_id: u32,
    x: f64,
    y: f64,
) -> (u32, f64, f64) {
    transformer
        .locate_in_monitor(x, y)
        .map_or((fallback_stream_id, x, y), |point| {
            (point.monitor_id, point.x, point.y)
        })
}

async fn inject_pointer_position(
    session_handle: &Arc<dyn crate::session::SessionHandle>,
    transformer: &CoordinateTransformer,
    fallback_stream_id: u32,
    x: f64,
    y: f64,
) -> Result<(), InputError> {
    let (stream_id, x, y) = locate_on_output(transformer, fallback_stream_id, x, y);
    session_handle
        .notify_pointer_motion_absolute(stream_id, x, y)
        .await
        .map_err(input_injection_err)
}

/// Map an IronRDP mouse button to the evdev `BTN_*` code the session
/// backends expect and to our own [`MouseButton`] for handler state tracking.
fn map_iron_button(button: IronMouseButton) -> (MouseButton, i32) {
    match button {
        IronMouseButton::Left => (MouseButton::Left, 272), // BTN_LEFT
        IronMouseButton::Right => (MouseButton::Right, 273), // BTN_RIGHT
        IronMouseButton::Middle => (MouseButton::Middle, 274), // BTN_MIDDLE
        IronMouseButton::X1 => (MouseButton::Extra1, 275), // BTN_SIDE
        IronMouseButton::X2 => (MouseButton::Extra2, 276), // BTN_EXTRA
        other => {
            warn!(
                "Unhandled MouseButton variant {:?}, treating as Left",
                other
            );
            (MouseButton::Left, 272)
        }
    }
}

/// Lamco RDP Input Handler
///
/// Bridges IronRDP input events to our Portal-based input injection system.
/// This handler receives keyboard and mouse events from RDP clients and forwards
/// them to the Wayland compositor through the RemoteDesktop portal.
///
/// Since IronRDP's trait methods are synchronous but portal operations are async,
/// we use channels and spawned tasks to bridge the gap.
/// Input event for batching/multiplexing
#[derive(Debug)]
pub enum InputEvent {
    /// Keyboard event from RDP client
    Keyboard(Arc<KeyBatch>),
    ResetUnicode,
    /// Mouse event from RDP client
    Mouse(IronMouseEvent),
    /// MS-RDPEI touch frame from RDP client. Never coalesced or dropped:
    /// unlike a mouse Move, a touch frame can carry a DOWN or UP transition
    /// whose loss would desync the per-contact state machine.
    Touch(TouchEventPdu),
    /// Close the current batch before taking input from the next client.
    Disconnect {
        reset_touch: bool,
    },
}

// Limit each run to the size of the input worker's initial batch.
const INPUT_BATCH_SIZE: usize = 16;
type KeyBatch = parking_lot::Mutex<Vec<IronKeyboardEvent>>;

// The input callbacks are synchronous. A single Unicode commit can fill
// the channel with press/release pairs while the consumer is injecting the
// previous batch. Share one slot for adjacent keys until it is drained.
#[derive(Clone)]
pub struct InputSender {
    tx: mpsc::Sender<InputEvent>,
    tail: Arc<parking_lot::Mutex<Weak<KeyBatch>>>,
}

impl InputSender {
    fn new(tx: mpsc::Sender<InputEvent>) -> Self {
        Self {
            tx,
            tail: Arc::default(),
        }
    }

    fn keyboard(
        &self,
        key: IronKeyboardEvent,
    ) -> Result<(), mpsc::error::TrySendError<InputEvent>> {
        let mut tail = self.tail.lock();
        if let Some(keys) = tail.upgrade() {
            let mut keys = keys.lock();
            // An empty vector means the receiver has already taken this run.
            if !keys.is_empty() && keys.len() < INPUT_BATCH_SIZE && !self.tx.is_closed() {
                keys.push(key);
                return Ok(());
            }
        }
        let keys = Arc::new(KeyBatch::new(vec![key]));
        self.tx.try_send(InputEvent::Keyboard(keys.clone()))?;
        *tail = Arc::downgrade(&keys);
        Ok(())
    }

    pub(super) fn try_send(
        &self,
        event: InputEvent,
    ) -> Result<(), mpsc::error::TrySendError<InputEvent>> {
        let mut tail = self.tail.lock();
        self.tx.try_send(event)?;
        *tail = Weak::new();
        Ok(())
    }

    async fn send(&self, event: InputEvent) {
        if let Ok(permit) = self.tx.reserve().await {
            let mut tail = self.tail.lock();
            permit.send(event);
            *tail = Weak::new();
        }
    }
}

enum KeyInput {
    Key(IronKeyboardEvent),
    Tap(char),
}

// The wlr virtual keyboard counts each modifier down, even for auto-repeat.
// Track successful injections separately from the scancode translator, which
// also resets on display reactivation and never sees Unicode input.
#[derive(Default)]
struct HeldKeys {
    letters: BTreeSet<u32>,
    // A scancode (None) and shifted Unicode keys (Some(keycode)) can hold
    // the same Shift. Only the last release should reach the keyboard.
    modifiers: BTreeMap<u32, BTreeSet<Option<u32>>>,
}

impl HeldKeys {
    fn should_send(&self, code: u32, pressed: bool, shift_for: Option<u32>) -> bool {
        self.modifiers
            .get(&code)
            .is_none_or(|sources| !pressed && sources.len() == 1 && sources.contains(&shift_for))
    }

    fn record(&mut self, code: u32, pressed: bool, shift_for: Option<u32>) {
        use lamco_rdp_input::keycodes::{
            KEY_A, KEY_L, KEY_LEFTALT, KEY_LEFTCTRL, KEY_LEFTMETA, KEY_M, KEY_P, KEY_Q,
            KEY_RIGHTALT, KEY_RIGHTCTRL, KEY_RIGHTMETA, KEY_RIGHTSHIFT, KEY_Z,
        };

        match code {
            KEY_Q..=KEY_P | KEY_A..=KEY_L | KEY_Z..=KEY_M => {
                if pressed {
                    self.letters.insert(code);
                } else {
                    self.letters.remove(&code);
                }
            }
            KEY_LEFTSHIFT | KEY_RIGHTSHIFT | KEY_LEFTCTRL | KEY_RIGHTCTRL | KEY_LEFTALT
            | KEY_RIGHTALT | KEY_LEFTMETA | KEY_RIGHTMETA => {
                if pressed {
                    self.modifiers.entry(code).or_default().insert(shift_for);
                } else if let Some(sources) = self.modifiers.get_mut(&code) {
                    sources.remove(&shift_for);
                    if sources.is_empty() {
                        self.modifiers.remove(&code);
                    }
                }
            }
            // Don't complete an action bound to releasing Space or Enter.
            _ => {}
        }
    }

    // Stop a repeating letter before lifting its modifiers.
    fn into_releases(self) -> impl Iterator<Item = u32> {
        self.letters.into_iter().chain(self.modifiers.into_keys())
    }
}

// Unicode PDUs carry UTF-16 units. A client may release the high surrogate
// before pressing the low one, or release both after pressing the pair.
// Only the presses form text. Send one balanced tap for the whole scalar.
fn decode_key(high: &mut Option<u16>, event: IronKeyboardEvent) -> Option<KeyInput> {
    use IronKeyboardEvent::{UnicodePressed, UnicodeReleased};

    let previous = high.take();
    match event {
        UnicodePressed(unit @ 0xd800..=0xdbff) => {
            *high = Some(unit);
            None
        }
        UnicodePressed(low @ 0xdc00..=0xdfff) => {
            let ch = char::decode_utf16([previous?, low]).next()?.ok()?;
            Some(KeyInput::Tap(ch))
        }
        UnicodeReleased(unit @ 0xd800..=0xdfff) => {
            *high = previous.filter(|&value| value == unit);
            None
        }
        other => Some(KeyInput::Key(other)),
    }
}

// Client order matters within a batch. A key release can follow a click
// in the very same RDP input packet.
enum QueuedInput {
    Keyboard(KeyInput),
    Mouse(IronMouseEvent),
    Touch(TouchEventPdu),
}

// Bound motion bursts without moving the pointer across another input.
fn queue_mouse(batch: &mut Vec<QueuedInput>, event: IronMouseEvent) {
    use IronMouseEvent::{Move, RelMove};
    use QueuedInput::Mouse;

    match (batch.last_mut(), event) {
        (Some(Mouse(last @ Move { .. })), next @ Move { .. }) => *last = next,
        (Some(Mouse(RelMove { x, y })), RelMove { x: dx, y: dy }) => {
            *x = x.saturating_add(dx);
            *y = y.saturating_add(dy);
        }
        (_, event) => batch.push(Mouse(event)),
    }
}

/// Lamco RDP input handler that bridges IronRDP input events to Portal injection
///
/// Receives keyboard and mouse events from RDP clients and injects them
/// into the Wayland compositor via the Portal RemoteDesktop API.
pub struct LamcoInputHandler {
    /// Session handle for input injection (abstraction over Portal/Mutter)
    session_handle: Arc<dyn crate::session::SessionHandle>,

    /// Keyboard event handler (pub for multiplexer access)
    pub keyboard_handler: Arc<Mutex<KeyboardHandler>>,

    /// Mouse event handler (pub for multiplexer access)
    pub mouse_handler: Arc<Mutex<MouseHandler>>,

    /// Coordinate transformer for multi-monitor support (pub for multiplexer access)
    pub coordinate_transformer: Arc<Mutex<CoordinateTransformer>>,

    /// Touch contact state tracker (MS-RDPEI), shared with the RDPEI DVC handler
    pub touch_handler: Arc<Mutex<TouchHandler>>,

    /// Primary stream node ID for input injection (PipeWire node ID). Shared, because a server
    /// that starts before its desktop session learns the node only when the capture is attached.
    primary_stream_id: Arc<std::sync::atomic::AtomicU32>,

    /// Input event queue sender (for multiplexer - bounded with drop policy)
    input_tx: InputSender,

    /// When the client last moved or clicked its pointer. The display
    /// handler holds back PointerPosition while this is recent: the client
    /// already draws that cursor itself, and a late echo drags it back.
    pub last_client_pointer: Arc<std::sync::Mutex<Option<Instant>>>,
}

impl LamcoInputHandler {
    pub fn new(
        session_handle: Arc<dyn crate::session::SessionHandle>,
        monitors: Vec<MonitorInfo>,
        primary_stream_id: u32,
        input_tx: mpsc::Sender<InputEvent>,
        mut input_rx: mpsc::Receiver<InputEvent>,
        mut shutdown_rx: tokio::sync::broadcast::Receiver<()>,
        frame_gate: lamco_pipewire::FrameGate,
    ) -> Result<Self, InputError> {
        let keyboard_handler = Arc::new(Mutex::new(KeyboardHandler::new()));
        let mouse_handler = Arc::new(Mutex::new(MouseHandler::new()));
        let touch_handler = Arc::new(Mutex::new(TouchHandler::new()));

        let coordinate_transformer = Arc::new(Mutex::new(CoordinateTransformer::new(monitors)?));

        debug!(
            "Input handler using PipeWire stream node ID: {}",
            primary_stream_id
        );

        // Start input batching task (10ms windows for responsive typing)
        // Receives from multiplexer input queue, batches, and sends to Portal
        let primary_stream_id = Arc::new(std::sync::atomic::AtomicU32::new(primary_stream_id));
        let primary_stream = Arc::clone(&primary_stream_id);
        let session_handle_clone = Arc::clone(&session_handle);
        let keyboard_clone = Arc::clone(&keyboard_handler);
        let mouse_clone = Arc::clone(&mouse_handler);
        let coord_clone = Arc::clone(&coordinate_transformer);
        let touch_clone = Arc::clone(&touch_handler);

        tokio::spawn(async move {
            let mut batch = Vec::with_capacity(INPUT_BATCH_SIZE);
            let mut mouse_pending = false;
            let mut high_surrogate = None;
            let mut held = HeldKeys::default();
            let mut disconnecting = false;
            let mut scroll = ScrollRemainder::default();
            let mut scroll_end = None;
            let mut last_flush = Instant::now();
            let batch_interval = tokio::time::Duration::from_millis(10);

            // Rate-limit input injection errors to avoid log spam when the
            // portal session becomes unresponsive (e.g. PipeWire stream pauses)
            let consecutive_mouse_errors = AtomicU64::new(0);
            let consecutive_kbd_errors = AtomicU64::new(0);
            let consecutive_touch_errors = AtomicU64::new(0);

            // Sustained injection failure (any of kbd/mouse/touch — they all
            // share the one underlying EIS connection, so whichever trips
            // first fixes all three) triggers an attempt to recover the
            // input session via the existing, idempotent, re-entrancy-safe
            // `activate_input()` — a no-op on strategies that don't need it,
            // a dead-socket check-and-reconnect on libei/mutter_direct. This
            // is what actually clears a KWin-style "EIS socket silently
            // died, RDP session otherwise fine" failure without requiring a
            // full server restart.
            let mut last_recovery_attempt: Option<Instant> = None;
            let mut maybe_recover_input_session = |count: u64| {
                if pipeline_decisions::should_attempt_injection_recovery(
                    count,
                    last_recovery_attempt.map(|t: Instant| t.elapsed()),
                ) {
                    last_recovery_attempt = Some(Instant::now());
                    warn!(
                        "Sustained injection failures ({count} consecutive) — attempting to recover the input session"
                    );
                    let recovery_handle = Arc::clone(&session_handle_clone);
                    tokio::spawn(async move {
                        match recovery_handle.activate_input().await {
                            Ok(()) => info!("Input session recovery succeeded"),
                            Err(e) => warn!("Input session recovery attempt failed: {e}"),
                        }
                    });
                }
            };

            loop {
                // A disconnect drains the current batch immediately. Don't mix
                // any of the next client's input into that last batch.
                let deadline = if disconnecting {
                    last_flush
                } else {
                    last_flush + batch_interval
                };
                tokio::select! {
                    // RDP wheel input has no end event. The wlr backend
                    // turns a zero vector into wl_pointer.axis_stop.
                    () = tokio::time::sleep_until(scroll_end.unwrap_or_else(tokio::time::Instant::now)),
                        if scroll_end.is_some() && !mouse_pending => {
                        scroll_end = None;
                        scroll = ScrollRemainder::default();
                        if session_handle_clone.session_type() == crate::session::SessionType::PortalGeneric {
                            let _ = session_handle_clone.notify_pointer_axis(0.0, 0.0).await;
                        }
                    }
                    Some(event) = input_rx.recv(), if !disconnecting => {
                        // Whatever the client just did is about to change the screen:
                        // take every captured frame again, so the first change isn't
                        // waiting on an idle sample.
                        frame_gate.open();
                        match event {
                            InputEvent::Keyboard(keys) => {
                                let keys = std::mem::take(&mut *keys.lock());
                                for kbd in keys {
                                    if let Some(key) = decode_key(&mut high_surrogate, kbd) {
                                        batch.push(QueuedInput::Keyboard(key));
                                    }
                                }
                            }
                            InputEvent::ResetUnicode => high_surrogate = None,
                            InputEvent::Mouse(mouse) => {
                                trace!("📥 Input queue: received mouse event");
                                queue_mouse(&mut batch, mouse);
                                mouse_pending = true;
                            }
                            InputEvent::Touch(pdu) => {
                                trace!("📥 Input queue: received touch frame");
                                batch.push(QueuedInput::Touch(pdu));
                            }
                            InputEvent::Disconnect { reset_touch } => {
                                disconnecting = true;
                                high_surrogate = None;
                                batch.retain(|event| !matches!(event, QueuedInput::Touch(_)));
                                if reset_touch {
                                    touch_clone.lock().await.reset();
                                    let _ = session_handle_clone.reset_touch().await;
                                }
                            }
                        }
                    }

                    // Armed only while something is queued: an always-on 10 ms tick
                    // woke the server 100 times a second with nothing to flush.
                    () = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)),
                        if disconnecting || !batch.is_empty() => {
                        let disconnected = std::mem::take(&mut disconnecting);
                        mouse_pending = false;
                        // Discard a queued batch instead of attempting it against a
                        // session the compositor has already torn down (PerConnection
                        // backends re-establish per client; there's a window between
                        // teardown and the next client's establish where input can
                        // still be queued here).
                        if !session_handle_clone.is_session_valid() {
                            trace!("Input session invalid, discarding {} events", batch.len());
                            batch.clear();
                            held = HeldKeys::default();
                            last_flush = Instant::now();
                            continue;
                        }
                        // The desktop's permission has no input device: The portal would
                        // refuse each of these, and each refusal was a warning.
                        if session_handle_clone.input_granted() == Some(false) {
                            held = HeldKeys::default();
                            batch.clear();
                            last_flush = Instant::now();
                            continue;
                        }

                        let mut events = batch.drain(..).peekable();
                        while let Some(event) = events.next() {
                            // EIS stages pointer events. Submit the run before the next
                            // key or touch so it sees the modifier state of the click.
                            let commit_pointer = matches!(event, QueuedInput::Mouse(_))
                                && !matches!(events.peek(), Some(QueuedInput::Mouse(_)));
                            let (kind, errors, result) = match event {
                                QueuedInput::Keyboard(key) => (
                                    "Keyboard", &consecutive_kbd_errors,
                                    Self::handle_keyboard_event_impl(
                                        &session_handle_clone, &keyboard_clone, &mut held, key
                                    ).await,
                                ),
                                QueuedInput::Mouse(mouse) => {
                                    if matches!(mouse, IronMouseEvent::VerticalScroll { .. }
                                        | IronMouseEvent::HorizontalScroll { .. } | IronMouseEvent::Scroll { .. })
                                        && session_handle_clone.session_type() == crate::session::SessionType::PortalGeneric {
                                        scroll_end = Some(tokio::time::Instant::now() + tokio::time::Duration::from_millis(100));
                                    }
                                    let result = Self::handle_mouse_event_impl(
                                        &session_handle_clone, &mouse_clone, &coord_clone,
                                        mouse, &mut scroll, primary_stream.load(Ordering::Acquire)
                                    ).await;
                                    ("Mouse", &consecutive_mouse_errors, result)
                                }
                                QueuedInput::Touch(pdu) => (
                                    "Touch", &consecutive_touch_errors,
                                    Self::handle_touch_event_impl(
                                        &session_handle_clone, &touch_clone, &coord_clone,
                                        pdu, primary_stream.load(Ordering::Acquire)
                                    ).await,
                                ),
                            };
                            if let Err(e) = result {
                                let count = errors.fetch_add(1, Ordering::Relaxed) + 1;
                                if count == 1 {
                                    warn!("{kind} injection failed: {e}");
                                } else if count.is_power_of_two() {
                                    warn!("{kind} injection failed ({count} consecutive): {e}");
                                }
                                maybe_recover_input_session(count);
                            } else {
                                let prev = errors.swap(0, Ordering::Relaxed);
                                if prev > 1 {
                                    info!("{kind} injection recovered after {prev} failures");
                                }
                            }
                            if commit_pointer && let Err(e) = session_handle_clone.commit_input_batch().await {
                                let count = consecutive_mouse_errors.fetch_add(1, Ordering::Relaxed) + 1;
                                warn!("Mouse input batch commit failed: {e}");
                                maybe_recover_input_session(count);
                            }
                        }

                        // A queued Ctrl+click must reach the compositor before
                        // Ctrl is released, even when the client exits at once.
                        if disconnected {
                            keyboard_clone.lock().await.reset();
                            for code in std::mem::take(&mut held).into_releases() {
                                if let Err(e) = session_handle_clone.notify_keyboard_keycode(code as i32, false).await {
                                    warn!("Could not release a held key: {e}");
                                }
                            }
                        }
                        last_flush = Instant::now();
                    }

                    _ = shutdown_rx.recv() => {
                        info!("🛑 Input batching task received shutdown signal");
                        break;
                    }
                }
            }

            let mouse_errs = consecutive_mouse_errors.load(Ordering::Relaxed);
            let kbd_errs = consecutive_kbd_errors.load(Ordering::Relaxed);
            let touch_errs = consecutive_touch_errors.load(Ordering::Relaxed);
            if mouse_errs > 0 || kbd_errs > 0 || touch_errs > 0 {
                info!(
                    "Input batching task stopped (pending errors: mouse={mouse_errs}, kbd={kbd_errs}, touch={touch_errs})"
                );
            } else {
                info!("Input batching task stopped");
            }
        });

        info!("Input batching task started (REAL task, 10ms flush interval)");

        Ok(Self {
            session_handle,
            keyboard_handler,
            mouse_handler,
            coordinate_transformer,
            touch_handler,
            primary_stream_id,
            input_tx: InputSender::new(input_tx),
            last_client_pointer: Arc::new(std::sync::Mutex::new(None)),
        })
    }

    /// Clone of the input event queue sender, for feeding events into the
    /// same batching pipeline from outside the mouse/keyboard callbacks
    /// (currently used by the RDPEI DVC handler for touch frames).
    pub fn input_sender(&self) -> InputSender {
        self.input_tx.clone()
    }

    pub(super) async fn notify_disconnect(&self, reset_touch: bool) {
        if self.session_handle.session_type() == crate::session::SessionType::PortalGeneric {
            self.input_tx
                .send(InputEvent::Disconnect { reset_touch })
                .await;
        }
    }

    /// Activate the input subsystem (deferred EIS creation).
    ///
    /// Called when the first RDP client connects. Delegates to the
    /// session handle's `activate_input()` which creates the EIS
    /// connection on-demand.
    pub async fn activate_input(&self) -> anyhow::Result<()> {
        self.session_handle.activate_input().await
    }

    /// Warp the pointer to an absolute position within a capture stream's
    /// own coordinate space, bypassing the normal RDP-client input path
    /// entirely.
    ///
    /// Used by orientation self-calibration (`orientation_calibration.rs`)
    /// to command a known cursor position at connection time and then
    /// locate it in the raw captured buffer, without waiting for or
    /// depending on real client input. `x`/`y` are stream-relative pixels —
    /// the same interpretation every `SessionHandle` implementation already
    /// gives this call for normal mouse control (Mutter's own
    /// `NotifyPointerMotionAbsolute(stream, x, y)` D-Bus method takes a
    /// stream identifier for exactly this reason).
    pub async fn warp_pointer_absolute(
        &self,
        stream_id: u32,
        x: f64,
        y: f64,
    ) -> anyhow::Result<()> {
        self.session_handle
            .notify_pointer_motion_absolute(stream_id, x, y)
            .await
    }

    /// How the capture delivers the cursor, when the session knows.
    pub fn capture_cursor_mode(&self) -> Option<crate::session::strategy::CursorMode> {
        self.session_handle.capture_cursor_mode()
    }

    /// Notify input handler that client reconnected
    ///
    /// Resets internal state to handle new client connection.
    /// Call this when reconnection is detected (e.g., display_updates channel recreated).
    pub async fn notify_reconnection(&self) {
        info!("🔄 Input handler: Client reconnected, resetting state");

        // Reset in queue order, after any units still waiting from the old client.
        self.input_tx.send(InputEvent::ResetUnicode).await;
        {
            let mut kbd = self.keyboard_handler.lock().await;
            *kbd = KeyboardHandler::new();
            debug!("Keyboard handler state reset");
        }

        {
            let mut mouse = self.mouse_handler.lock().await;
            *mouse = MouseHandler::new();
            debug!("Mouse handler state reset");
        }

        {
            let mut touch = self.touch_handler.lock().await;
            if let Err(e) = self.session_handle.reset_touch().await {
                warn!("Could not clear active contacts: {e}");
            }
            touch.reset();
            debug!("Touch handler state reset");
        }

        info!("✅ Input handler ready for reconnected client");
    }

    /// The outputs input goes to, once the desktop session's capture is attached: Their pointer
    /// mapping and the primary output's node.
    pub async fn attach_outputs(
        &self,
        monitors: Vec<MonitorInfo>,
        primary_stream_id: u32,
    ) -> Result<(), InputError> {
        self.update_monitors(monitors).await?;
        self.primary_stream_id
            .store(primary_stream_id, Ordering::Release);
        Ok(())
    }

    /// Update coordinate transformer when monitor configuration changes
    ///
    /// This should be called when the RDP client requests a different resolution
    /// or when monitor configuration changes.
    pub async fn update_monitors(&self, monitors: Vec<MonitorInfo>) -> Result<(), InputError> {
        let mut transformer = self.coordinate_transformer.lock().await;
        *transformer = CoordinateTransformer::new(monitors)?;
        debug!("Updated monitor configuration");
        Ok(())
    }

    /// Refresh the session strategy's own stream position/size cache (see
    /// `SessionHandle::update_streams`) after a resize. Strategies without
    /// such a cache no-op.
    pub async fn update_streams(&self, streams: Vec<crate::session::strategy::StreamInfo>) {
        self.session_handle.update_streams(streams).await;
        debug!("Updated session strategy stream cache");
    }

    /// Handle keyboard event implementation (static for batching task)
    async fn handle_keyboard_event_impl(
        session_handle: &Arc<dyn crate::session::SessionHandle>,
        keyboard_handler: &Arc<Mutex<KeyboardHandler>>,
        held: &mut HeldKeys,
        event: KeyInput,
    ) -> Result<(), InputError> {
        let event = match event {
            KeyInput::Key(event) => event,
            KeyInput::Tap(ch) => {
                let keysym = 0x0100_0000 + u32::from(ch);
                for pressed in [true, false] {
                    session_handle
                        .notify_keyboard_keysym(keysym, pressed)
                        .await
                        .map_err(input_injection_err)?;
                }
                return Ok(());
            }
        };

        let track = session_handle.session_type() == crate::session::SessionType::PortalGeneric;
        let mut inject = async |code: u32, pressed: bool, shift_for: Option<u32>| {
            if !track || held.should_send(code, pressed, shift_for) {
                session_handle
                    .notify_keyboard_keycode(code as i32, pressed)
                    .await
                    .map_err(input_injection_err)?;
            }
            if track {
                held.record(code, pressed, shift_for);
            }
            Ok::<(), InputError>(())
        };

        let mut keyboard = keyboard_handler.lock().await;
        match event {
            IronKeyboardEvent::Pressed { code, extended } => {
                // Log V key specifically to trace Ctrl+V paste operations
                if code == 0x2F {
                    // V key scancode
                    info!(
                        "⌨️ V key pressed (scancode=0x{:02X}, extended={})",
                        code, extended
                    );
                }
                trace!("Keyboard pressed: code={}, extended={}", code, extended);

                let kbd_event = keyboard.handle_key_down(code as u16, extended, false)?;

                let keycode = match kbd_event {
                    crate::input::KeyboardEvent::KeyDown { keycode, .. }
                    | crate::input::KeyboardEvent::KeyRepeat { keycode, .. } => keycode,
                    crate::input::KeyboardEvent::KeyUp { keycode, .. } => {
                        // handle_key_down returned KeyUp (shouldn't happen but handle gracefully)
                        warn!(
                            "handle_key_down returned KeyUp for code {} - using keycode anyway",
                            code
                        );
                        keycode
                    }
                    #[expect(
                        unreachable_patterns,
                        reason = "defensive: future KeyboardEvent variants"
                    )]
                    other => {
                        error!("handle_key_down returned unexpected event: {:?}", other);
                        return Err(InputError::InvalidKeyEvent(format!(
                            "Unexpected event type: {other:?}"
                        )));
                    }
                };

                // Log V key injection to Portal
                if keycode == 47 {
                    // evdev KEY_V
                    info!(
                        "⌨️ Injecting V key press to Portal (evdev keycode={})",
                        keycode
                    );
                }

                inject(keycode, true, None).await?;
            }

            IronKeyboardEvent::Released { code, extended } => {
                // Log V key releases
                if code == 0x2F {
                    // V key scancode
                    info!(
                        "⌨️ V key released (scancode=0x{:02X}, extended={})",
                        code, extended
                    );
                }
                trace!("Keyboard released: code={}, extended={}", code, extended);

                let kbd_event = keyboard.handle_key_up(code as u16, extended, false)?;

                let keycode = match kbd_event {
                    crate::input::KeyboardEvent::KeyUp { keycode, .. } => keycode,
                    _ => {
                        return Err(InputError::InvalidKeyEvent(
                            "Unexpected event type".to_string(),
                        ));
                    }
                };

                // Log V key injection release to Portal
                if keycode == 47 {
                    // evdev KEY_V
                    info!(
                        "⌨️ Injecting V key release to Portal (evdev keycode={})",
                        keycode
                    );
                }

                inject(keycode, false, None).await?;
            }

            IronKeyboardEvent::UnicodePressed(unicode) => {
                if let Some((keycode, needs_shift)) = unicode_to_evdev(unicode) {
                    // Fast path: ASCII characters mapped to evdev keycodes
                    debug!(
                        "Unicode press 0x{:04X} -> evdev {} (shift={})",
                        unicode, keycode, needs_shift
                    );
                    if needs_shift {
                        inject(KEY_LEFTSHIFT, true, Some(keycode)).await?;
                    }
                    inject(keycode, true, None).await?;
                } else {
                    // Keysym path: CJK, accented, and other non-ASCII characters.
                    // XKB Unicode keysyms: 0x01000000 + Unicode code point.
                    let keysym = 0x0100_0000_u32 + u32::from(unicode);
                    debug!("Unicode press 0x{:04X} -> keysym 0x{:08X}", unicode, keysym);
                    session_handle
                        .notify_keyboard_keysym(keysym, true)
                        .await
                        .map_err(input_injection_err)?;
                }
            }

            IronKeyboardEvent::UnicodeReleased(unicode) => {
                if let Some((keycode, needs_shift)) = unicode_to_evdev(unicode) {
                    debug!(
                        "Unicode release 0x{:04X} -> evdev {} (shift={})",
                        unicode, keycode, needs_shift
                    );
                    inject(keycode, false, None).await?;
                    if needs_shift {
                        inject(KEY_LEFTSHIFT, false, Some(keycode)).await?;
                    }
                } else {
                    let keysym = 0x0100_0000_u32 + u32::from(unicode);
                    debug!(
                        "Unicode release 0x{:04X} -> keysym 0x{:08X}",
                        unicode, keysym
                    );
                    session_handle
                        .notify_keyboard_keysym(keysym, false)
                        .await
                        .map_err(input_injection_err)?;
                }
            }

            IronKeyboardEvent::Synchronize(flags) => {
                trace!("Keyboard synchronize: {:?}", flags);
                // Update toggle key states based on sync flags
                // The flags tell us the client's current Caps/Num/Scroll lock states
                // We should sync our local state but portal doesn't have direct sync API
                // This is handled implicitly when keys are pressed
            }
        }

        Ok(())
    }

    /// Handle mouse event with full error handling and logging
    /// Handle mouse event implementation (static for batching task)
    async fn handle_mouse_event_impl(
        session_handle: &Arc<dyn crate::session::SessionHandle>,
        mouse_handler: &Arc<Mutex<MouseHandler>>,
        coordinate_transformer: &Arc<Mutex<CoordinateTransformer>>,
        event: IronMouseEvent,
        scroll: &mut ScrollRemainder,
        stream_id: u32,
    ) -> Result<(), InputError> {
        let mut mouse = mouse_handler.lock().await;
        let mut transformer = coordinate_transformer.lock().await;

        match event {
            IronMouseEvent::Move { x, y } => {
                trace!("Mouse move: x={}, y={}", x, y);

                let mouse_event =
                    mouse.handle_absolute_move(x as u32, y as u32, &mut transformer)?;

                let (stream_x, stream_y) = match mouse_event {
                    crate::input::MouseEvent::Move { x, y, .. } => (x, y),
                    _ => {
                        return Err(InputError::InvalidMouseEvent(
                            "Unexpected event type".to_string(),
                        ));
                    }
                };

                inject_pointer_position(
                    session_handle,
                    &transformer,
                    stream_id,
                    stream_x,
                    stream_y,
                )
                .await?;
            }

            IronMouseEvent::RelMove { x, y } => {
                trace!("Mouse relative move: dx={}, dy={}", x, y);

                let mouse_event = mouse.handle_relative_move(x, y, &mut transformer)?;

                let (stream_x, stream_y) = match mouse_event {
                    crate::input::MouseEvent::Move { x, y, .. } => (x, y),
                    _ => {
                        return Err(InputError::InvalidMouseEvent(
                            "Unexpected event type".to_string(),
                        ));
                    }
                };

                // We converted relative to absolute already
                inject_pointer_position(
                    session_handle,
                    &transformer,
                    stream_id,
                    stream_x,
                    stream_y,
                )
                .await?;
            }

            IronMouseEvent::Button {
                x,
                y,
                button,
                pressed,
            } => {
                let (local_button, evdev_code) = map_iron_button(button);
                trace!(
                    "Mouse button: {:?} pressed={} at x={}, y={}",
                    local_button, pressed, x, y
                );

                let mouse_event = if pressed {
                    mouse.handle_button_down(
                        local_button,
                        Some((x as u32, y as u32)),
                        &mut transformer,
                    )?
                } else {
                    mouse.handle_button_up(
                        local_button,
                        Some((x as u32, y as u32)),
                        &mut transformer,
                    )?
                };

                // Position a touch/tap-style client never sent a preceding
                // Move for must be applied before the click, or the click
                // lands at the last stale cursor position instead of where
                // the client actually pressed (IronRDP#1466).
                let position = match mouse_event {
                    crate::input::MouseEvent::ButtonDown { position, .. }
                    | crate::input::MouseEvent::ButtonUp { position, .. } => position,
                    _ => {
                        return Err(InputError::InvalidMouseEvent(
                            "Unexpected event type".to_string(),
                        ));
                    }
                };
                if let Some((stream_x, stream_y)) = position {
                    inject_pointer_position(
                        session_handle,
                        &transformer,
                        stream_id,
                        stream_x,
                        stream_y,
                    )
                    .await?;
                }

                // Staged, not committed here -- flushed as one atomic frame
                // with any other pointer-device (button/scroll) event from
                // this same coalesced batch once the caller's loop finishes
                // and calls commit_input_batch(). The MotionAbsolute reposition
                // above is a *different* EIS device (pointer_absolute), so it
                // is not part of this batch and still commits its own frame
                // immediately -- EIS `frame()` is per-device, so a
                // cross-device sequence can't be made atomic this way
                // regardless; sending the reposition first (as above) is
                // already the best available mitigation for that case.
                session_handle
                    .stage_pointer_button(evdev_code, pressed)
                    .await
                    .map_err(input_injection_err)?;
            }

            IronMouseEvent::ButtonRel {
                x,
                y,
                button,
                pressed,
            } => {
                let (local_button, evdev_code) = map_iron_button(button);
                trace!(
                    "Mouse button (relative source): {:?} pressed={} at x={}, y={}",
                    local_button, pressed, x, y
                );

                // x/y are the accumulated position MS-RDPBCGR 2.2.8.1.1.3.1.1.7
                // reports the delta was applied at; saturate rather than cast, since
                // a client's cumulative deltas going negative shouldn't wrap into a
                // huge position far off-screen.
                let position = Some((u32::try_from(x).unwrap_or(0), u32::try_from(y).unwrap_or(0)));

                let mouse_event = if pressed {
                    mouse.handle_button_down(local_button, position, &mut transformer)?
                } else {
                    mouse.handle_button_up(local_button, position, &mut transformer)?
                };

                // Same reasoning as the absolute Button case above: reposition
                // before the click so it doesn't land at a stale cursor position.
                let position = match mouse_event {
                    crate::input::MouseEvent::ButtonDown { position, .. }
                    | crate::input::MouseEvent::ButtonUp { position, .. } => position,
                    _ => {
                        return Err(InputError::InvalidMouseEvent(
                            "Unexpected event type".to_string(),
                        ));
                    }
                };
                if let Some((stream_x, stream_y)) = position {
                    inject_pointer_position(
                        session_handle,
                        &transformer,
                        stream_id,
                        stream_x,
                        stream_y,
                    )
                    .await?;
                }

                session_handle
                    .stage_pointer_button(evdev_code, pressed)
                    .await
                    .map_err(input_injection_err)?;
            }

            IronMouseEvent::VerticalScroll { value } => {
                // RDP wheel is 120-units per notch. Forward as discrete detents:
                // EIS strategies emit true scroll_discrete, others fall back to
                // the continuous conversion in the trait default. Staged, not
                // committed -- see the Button arm's comment above.
                //
                // RDP counts wheel-forward (scroll up) as positive, while libei,
                // wl_pointer and the RemoteDesktop portal count scroll down as
                // positive, so the vertical axis flips here, once, for every
                // strategy. RDP's horizontal convention (positive = right)
                // already matches theirs.
                let dy = -i32::from(value);
                trace!(value, dy, "RDP vertical wheel");
                mouse.handle_scroll(0, dy)?;
                session_handle
                    .stage_pointer_axis_discrete(0, dy)
                    .await
                    .map_err(input_injection_err)?;
            }

            IronMouseEvent::HorizontalScroll { value } => {
                let dx = i32::from(value);
                trace!(value, dx, "RDP horizontal wheel");
                mouse.handle_scroll(dx, 0)?;
                session_handle
                    .stage_pointer_axis_discrete(dx, 0)
                    .await
                    .map_err(input_injection_err)?;
            }

            IronMouseEvent::Scroll { x, y } => {
                // FreeRDP's AINPUT channel carries the wheel as RDP units in
                // 16.16 fixed point (client/common/client.c); unscaled, one
                // notch replays as 65536 detents. Same sign convention as the
                // RDP wheel, so the vertical axis flips as above.
                if session_handle.session_type() == crate::session::SessionType::PortalGeneric {
                    let (dx, dy) = scroll.sample(x, y);
                    if dx != 0.0 || dy != 0.0 {
                        session_handle
                            .stage_pointer_axis(dx, dy)
                            .await
                            .map_err(input_injection_err)?;
                    }
                    return Ok(());
                }
                let dx = x / AINPUT_WHEEL_SCALE;
                let dy = -(y / AINPUT_WHEEL_SCALE);
                trace!(x, y, dx, dy, "AINPUT wheel");
                mouse.handle_scroll(dx, dy)?;
                session_handle
                    .stage_pointer_axis_discrete(dx, dy)
                    .await
                    .map_err(input_injection_err)?;
            }

            other => {
                warn!("Unhandled mouse event variant: {:?}", other);
            }
        }

        Ok(())
    }

    /// Handle an MS-RDPEI touch frame (static for batching task).
    async fn handle_touch_event_impl(
        session_handle: &Arc<dyn crate::session::SessionHandle>,
        touch_handler: &Arc<Mutex<TouchHandler>>,
        coordinate_transformer: &Arc<Mutex<CoordinateTransformer>>,
        pdu: TouchEventPdu,
        stream_id: u32,
    ) -> Result<(), InputError> {
        let mut touch = touch_handler.lock().await;
        let mut transformer = coordinate_transformer.lock().await;

        for frame in pdu.frames {
            for contact in frame.contacts {
                let flags = touch_contact_flags_from_iron(contact.contact_flags);
                let event = touch.handle_contact(
                    contact.contact_id,
                    contact.x,
                    contact.y,
                    flags,
                    &mut transformer,
                )?;

                match event {
                    Some(LamcoTouchEvent::Down { slot, x, y }) => {
                        let (stream_id, x, y) = locate_on_output(&transformer, stream_id, x, y);
                        session_handle
                            .notify_touch_down(stream_id, slot, x, y)
                            .await
                            .map_err(input_injection_err)?;
                    }
                    Some(LamcoTouchEvent::Motion { slot, x, y }) => {
                        let (stream_id, x, y) = locate_on_output(&transformer, stream_id, x, y);
                        session_handle
                            .notify_touch_motion(stream_id, slot, x, y)
                            .await
                            .map_err(input_injection_err)?;
                    }
                    Some(LamcoTouchEvent::Up { slot }) => {
                        session_handle
                            .notify_touch_up(slot)
                            .await
                            .map_err(input_injection_err)?;
                    }
                    None => {}
                }
            }
            session_handle
                .commit_touch_frame()
                .await
                .map_err(input_injection_err)?;
        }

        Ok(())
    }
}

/// Decode the MS-RDPEI wire `contactFlags` bit field into the plain booleans
/// [`TouchHandler::handle_contact`] expects — kept decoupled from any
/// IronRDP crate type, matching how mouse button decoding takes raw wire
/// values rather than a foreign PDU type.
fn touch_contact_flags_from_iron(flags: IronTouchFlags) -> TouchContactFlags {
    TouchContactFlags {
        down: flags.contains(IronTouchFlags::DOWN),
        update: flags.contains(IronTouchFlags::UPDATE),
        up: flags.contains(IronTouchFlags::UP),
        in_range: flags.contains(IronTouchFlags::INRANGE),
        in_contact: flags.contains(IronTouchFlags::INCONTACT),
        canceled: flags.contains(IronTouchFlags::CANCELED),
    }
}

impl RdpServerInputHandler for LamcoInputHandler {
    fn keyboard(&mut self, event: IronKeyboardEvent) {
        let gate = crate::login::gate();
        if !gate.is_open() {
            gate.keyboard(&event);
            return;
        }
        trace!("⌨️  Input multiplexer: routing keyboard to queue");
        if let Err(e) = self.input_tx.keyboard(event) {
            error!("Failed to queue keyboard event for batching: {}", e);
        }
    }

    fn mouse(&mut self, event: IronMouseEvent) {
        let gate = crate::login::gate();
        if !gate.is_open() {
            gate.mouse(&event);
            return;
        }
        trace!("🖱️  Input multiplexer: routing mouse to queue");
        if let Ok(mut at) = self.last_client_pointer.lock() {
            *at = Some(Instant::now());
        }
        // Position events (Move/RelMove) are coalesce-safe: if the channel
        // is full the dropped event will be effectively replaced by the
        // next arriving position. Buttons and scrolls cannot be dropped
        // without semantic loss, so they remain ERROR.
        let is_position_event = matches!(
            &event,
            IronMouseEvent::Move { .. } | IronMouseEvent::RelMove { .. }
        );
        if let Err(e) = self.input_tx.try_send(InputEvent::Mouse(event)) {
            if is_position_event {
                trace!("Dropped queued mouse position event: {}", e);
            } else {
                error!("Failed to queue mouse event for batching: {}", e);
            }
        }
    }
}

/// RdpServer needs ownership but we want to share state
impl Clone for LamcoInputHandler {
    fn clone(&self) -> Self {
        Self {
            session_handle: Arc::clone(&self.session_handle),
            keyboard_handler: Arc::clone(&self.keyboard_handler),
            mouse_handler: Arc::clone(&self.mouse_handler),
            coordinate_transformer: Arc::clone(&self.coordinate_transformer),
            touch_handler: Arc::clone(&self.touch_handler),
            primary_stream_id: Arc::clone(&self.primary_stream_id),
            input_tx: self.input_tx.clone(),
            last_client_pointer: Arc::clone(&self.last_client_pointer),
        }
    }
}

/// Maps a client-negotiated keyboard layout identifier (KLID, the low word of
/// a Windows locale identifier; MS-RDPBCGR 2.2.1.3.2 `keyboardLayout`) to a
/// layout string understood by `lamco_rdp_input::KeyboardHandler::set_layout`.
///
/// Only locales with a real (non-empty) override table in `ScancodeMapper`
/// are mapped; anything else falls back to `"us"`, matching the pre-existing
/// default. CJK and Indic-phonetic input arrive as Unicode keyboard events
/// (`IronKeyboardEvent::UnicodePressed`/`UnicodeReleased`, handled separately
/// below) and are unaffected by this mapping either way.
fn klid_to_layout_str(klid: u32) -> &'static str {
    match klid {
        0x0409 => "us",
        0x0809 => "uk",
        0x0407 => "de",
        0x040c => "fr",
        0x080c => "be",
        0x0410 => "it",
        0x040a => "es",
        0x0816 => "pt",
        _ => "us",
    }
}

/// Applies the client's negotiated keyboard layout to the session's
/// [`KeyboardHandler`] as soon as it is known.
///
/// IronRDP surfaces the negotiated layout via
/// [`ironrdp_server::ConnectionHandler::on_connection_info`], fired once per
/// connection before the session loop starts. This handler is built fresh
/// per connection (mirroring the fresh [`LamcoInputHandler`] each connection
/// already gets), so it needs no connection-identity bookkeeping of its own.
pub struct KeyboardLayoutConnectionHandler {
    keyboard_handler: Arc<Mutex<KeyboardHandler>>,
    client_monitors: Arc<std::sync::atomic::AtomicUsize>,
    client_scale_request: Arc<std::sync::atomic::AtomicU32>,
    client_capture: crate::audio::ClientCapture,
}

impl KeyboardLayoutConnectionHandler {
    /// `client_monitors` receives the number of monitors each connection's
    /// client announces, for the display handler to read when it settles the
    /// desktop size, and `client_capture` whether it offered its microphone,
    /// for the AUDIN handler.
    pub fn new(
        keyboard_handler: Arc<Mutex<KeyboardHandler>>,
        client_monitors: Arc<std::sync::atomic::AtomicUsize>,
        client_scale_request: Arc<std::sync::atomic::AtomicU32>,
        client_capture: crate::audio::ClientCapture,
    ) -> Self {
        Self {
            keyboard_handler,
            client_monitors,
            client_scale_request,
            client_capture,
        }
    }
}

impl ironrdp_server::ConnectionHandler for KeyboardLayoutConnectionHandler {
    fn on_connection_info(&mut self, info: &ironrdp_server::ConnectionInfo) {
        info!(
            peer = ?info.peer_addr,
            keyboard_layout = format_args!("{:#06x}", info.keyboard_layout),
            keyboard_type = ?info.keyboard_type,
            keyboard_subtype = info.keyboard_subtype,
            ime = ?info.ime_file_name,
            desktop_scale = ?info.desktop_scale_factor,
            device_scale = ?info.device_scale_factor,
            performance = ?info.performance_flags,
            monitors = info.client_monitors.len(),
            "Client connection"
        );
        crate::login::gate().set_keyboard_layout(info.keyboard_layout);
        crate::login::gate().connection_identified(info.auto_reconnect);
        self.client_monitors.store(
            info.client_monitors.len(),
            std::sync::atomic::Ordering::Release,
        );
        if let Some(percent) = super::pipeline_decisions::client_scale_percent(
            info.desktop_scale_factor,
            info.device_scale_factor,
        ) {
            self.client_scale_request
                .store(percent, std::sync::atomic::Ordering::Relaxed);
        }
        self.client_capture.record(info.client_info_flags);
        let layout = klid_to_layout_str(info.keyboard_layout);
        match self.keyboard_handler.try_lock() {
            Ok(mut kbd) => {
                kbd.set_layout(layout);
                debug!(
                    keyboard_layout = info.keyboard_layout,
                    layout, "Applied negotiated keyboard layout"
                );
            }
            Err(_) => {
                // Fires once at connection setup, before any keystroke could
                // possibly be in flight; contention here would indicate a bug
                // elsewhere, not a real race. Fail open to the "us" default
                // already set at construction rather than blocking.
                warn!(
                    keyboard_layout = info.keyboard_layout,
                    layout, "Could not acquire keyboard handler lock to apply negotiated layout"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn unicode_burst_preserves_presses_and_releases() {
        use super::{
            InputEvent, InputSender,
            IronKeyboardEvent::{UnicodePressed, UnicodeReleased},
        };

        let (tx, mut rx) = tokio::sync::mpsc::channel(256);
        let sender = InputSender::new(tx);
        let mut expected = Vec::new();
        for unit in "中文🙂".repeat(180).encode_utf16() {
            sender.keyboard(UnicodePressed(unit)).unwrap();
            sender.keyboard(UnicodeReleased(unit)).unwrap();
            expected.extend([(unit, true), (unit, false)]);
        }
        let mut received = Vec::new();
        while let Ok(InputEvent::Keyboard(keys)) = rx.try_recv() {
            for key in std::mem::take(&mut *keys.lock()) {
                received.push(match key {
                    UnicodePressed(u) => (u, true),
                    UnicodeReleased(u) => (u, false),
                    _ => unreachable!(),
                });
            }
        }
        assert_eq!(received, expected);
    }

    #[test]
    fn key_slots_are_bounded_and_stop_accepting_keys_on_close() {
        use super::{
            InputEvent, InputSender,
            IronKeyboardEvent::{UnicodePressed, UnicodeReleased},
        };
        use tokio::sync::mpsc::error::TrySendError::{Closed, Full};

        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let sender = InputSender::new(tx);
        for _ in 0..super::INPUT_BATCH_SIZE {
            sender.keyboard(UnicodePressed(1)).unwrap();
        }
        assert!(matches!(sender.keyboard(UnicodePressed(1)), Err(Full(_))));
        assert!(matches!(rx.try_recv(), Ok(InputEvent::Keyboard(_))));
        sender.keyboard(UnicodePressed(1)).unwrap();
        rx.close();
        assert!(matches!(
            sender.keyboard(UnicodeReleased(1)),
            Err(Closed(_))
        ));
    }

    #[tokio::test]
    async fn queued_keys_do_not_cross_other_input_or_disconnect() {
        use super::{InputEvent, InputSender, IronKeyboardEvent::UnicodePressed, IronMouseEvent};

        let (tx, mut rx) = tokio::sync::mpsc::channel(5);
        let sender = InputSender::new(tx);
        let other = sender.clone();
        sender.keyboard(UnicodePressed(1)).unwrap();
        other
            .try_send(InputEvent::Mouse(IronMouseEvent::Move { x: 1, y: 1 }))
            .unwrap();
        sender.keyboard(UnicodePressed(2)).unwrap();
        other
            .send(InputEvent::Disconnect { reset_touch: false })
            .await;
        sender.keyboard(UnicodePressed(3)).unwrap();
        for expected in 1..=3 {
            let InputEvent::Keyboard(keys) = rx.try_recv().unwrap() else {
                panic!()
            };
            assert!(matches!(keys.lock().as_slice(), [UnicodePressed(n)] if *n == expected));
            match expected {
                1 => assert!(matches!(rx.try_recv(), Ok(InputEvent::Mouse(_)))),
                2 => assert!(matches!(rx.try_recv(), Ok(InputEvent::Disconnect { .. }))),
                _ => assert!(rx.is_empty()),
            }
        }
    }

    #[test]
    fn only_adjacent_pointer_motion_is_coalesced() {
        use super::{
            IronMouseEvent::{Move, RelMove},
            KeyInput,
            QueuedInput::{Keyboard, Mouse},
            queue_mouse,
        };

        let mut batch = Vec::new();
        queue_mouse(&mut batch, Move { x: 1, y: 1 });
        queue_mouse(&mut batch, Move { x: 2, y: 2 });
        batch.push(Keyboard(KeyInput::Tap('a')));
        queue_mouse(&mut batch, Move { x: 3, y: 3 });
        queue_mouse(&mut batch, RelMove { x: 5, y: 10 });
        queue_mouse(&mut batch, RelMove { x: 1, y: -12 });
        assert!(matches!(
            batch.as_slice(),
            [
                Mouse(Move { x: 2, y: 2 }),
                Keyboard(_),
                Mouse(Move { x: 3, y: 3 }),
                Mouse(RelMove { x: 6, y: -2 })
            ]
        ));
    }

    #[test]
    fn one_up_balances_repeated_modifier_downs() {
        use lamco_rdp_input::keycodes::{KEY_A, KEY_LEFTCTRL, KEY_LEFTMETA, KEY_RIGHTCTRL};

        for code in [KEY_LEFTMETA, KEY_LEFTCTRL] {
            let mut held = super::HeldKeys::default();
            for i in 0..16 {
                assert_eq!(held.should_send(code, true, None), i == 0);
                held.record(code, true, None);
                assert!(held.should_send(KEY_A, true, None));
                held.record(KEY_A, true, None);
            }
            assert!(held.should_send(KEY_RIGHTCTRL, true, None));
            assert!(held.should_send(code, false, None));
            held.record(code, false, None);
            assert!(held.should_send(code, true, None));
            assert!(held.should_send(code, false, None));
        }
    }

    #[test]
    fn only_the_last_user_of_shift_releases_it() {
        use lamco_rdp_input::keycodes::{KEY_A, KEY_B, KEY_LEFTSHIFT};

        let mut held = super::HeldKeys::default();
        held.record(KEY_LEFTSHIFT, true, None);
        for source in [Some(KEY_A), Some(KEY_B)] {
            assert!(!held.should_send(KEY_LEFTSHIFT, true, source));
            held.record(KEY_LEFTSHIFT, true, source);
        }
        for source in [Some(KEY_A), None] {
            assert!(!held.should_send(KEY_LEFTSHIFT, false, source));
            held.record(KEY_LEFTSHIFT, false, source);
        }
        assert!(held.should_send(KEY_LEFTSHIFT, false, Some(KEY_B)));
    }

    #[test]
    fn disconnect_stops_letters_before_releasing_modifiers() {
        use lamco_rdp_input::keycodes::{KEY_A, KEY_B, KEY_ENTER, KEY_LEFTSHIFT, KEY_SPACE};

        let mut held = super::HeldKeys::default();
        for key in [KEY_LEFTSHIFT, KEY_A, KEY_A, KEY_B, KEY_SPACE, KEY_ENTER] {
            held.record(key, true, None);
        }
        held.record(KEY_B, false, None);
        held.record(KEY_LEFTSHIFT, true, Some(KEY_A));
        assert!(held.into_releases().eq([KEY_A, KEY_LEFTSHIFT]));
    }

    #[test]
    fn disconnect_only_releases_letters_and_modifiers() {
        let mut held = super::HeldKeys::default();
        for code in 0..=255 {
            held.record(code, true, None);
            held.record(code, true, None);
        }
        held.record(42, false, None);
        held.record(30, false, None);
        let expected = (16..=25)
            .chain(31..=38)
            .chain(44..=50)
            .chain([29, 54, 56, 97, 100, 125, 126]);
        assert!(held.into_releases().eq(expected));
    }

    #[test]
    fn fractional_scroll_conserves_distance_and_direction() {
        let mut scroll = super::ScrollRemainder::default();
        let mut distance = (0., 0.);
        for _ in 0..1024 {
            let (dx, dy) = scroll.sample(512, -1024);
            distance.0 += dx;
            distance.1 += dy;
        }
        assert_eq!(distance, (1., 2.));
        assert_eq!(scroll.sample(-120 << 16, 120 << 16), (-15., -15.));
        assert_eq!(scroll.sample(1024, -1024), (0., 0.));
        assert_eq!(scroll.sample(-1024, 1024), (0., 0.));
        assert_eq!(scroll.sample(i32::MIN, i32::MIN), (-4096., 4096.));
    }

    use super::{CoordinateTransformer, MonitorInfo, locate_on_output};

    fn output(node_id: u32, x: u32, width: u32, primary: bool) -> MonitorInfo {
        MonitorInfo {
            id: node_id,
            name: format!("Monitor {node_id}"),
            x: x as i32,
            y: 0,
            width,
            height: 800,
            dpi: 96.0,
            scale_factor: 1.0,
            stream_x: x,
            stream_y: 0,
            stream_width: width,
            stream_height: 800,
            is_primary: primary,
        }
    }

    #[test]
    fn a_click_on_the_second_output_goes_to_its_stream_at_the_position_within_it() {
        let mut transformer = CoordinateTransformer::new(vec![
            output(71, 0, 1280, true),
            output(72, 1280, 1280, false),
        ])
        .unwrap();
        transformer.set_sub_pixel_enabled(false);

        let (x, y) = transformer.rdp_to_stream(1280 + 300, 200).unwrap();
        assert_eq!(locate_on_output(&transformer, 71, x, y), (72, 300.0, 200.0));

        let (x, y) = transformer.rdp_to_stream(300, 200).unwrap();
        assert_eq!(locate_on_output(&transformer, 71, x, y), (71, 300.0, 200.0));
    }

    #[test]
    fn test_input_handler_clone() {
        // Verify clone compiles and works
        // Full tests require portal mocking
    }

    #[test]
    fn connection_handler_records_how_many_monitors_the_client_announced() {
        use std::sync::{
            Arc,
            atomic::{AtomicU32, AtomicUsize, Ordering},
        };

        use ironrdp_pdu::gcc::{KeyboardType, Monitor, MonitorFlags};
        use ironrdp_server::{ConnectionHandler, ConnectionInfo};

        use super::{KeyboardHandler, KeyboardLayoutConnectionHandler};

        let count = Arc::new(AtomicUsize::new(7));
        let scale = Arc::new(AtomicU32::new(0));
        let keyboard = Arc::new(tokio::sync::Mutex::new(KeyboardHandler::new()));
        let mut handler = KeyboardLayoutConnectionHandler::new(
            keyboard,
            Arc::clone(&count),
            Arc::clone(&scale),
            crate::audio::ClientCapture::default(),
        );

        let mut info = ConnectionInfo::new(0x0409, KeyboardType(4), String::new());
        let monitor = |left, flags| Monitor {
            left,
            top: 0,
            right: left + 1279,
            bottom: 799,
            flags,
        };
        info.client_monitors = vec![
            monitor(0, MonitorFlags::PRIMARY),
            monitor(1280, MonitorFlags::empty()),
        ];
        info.desktop_scale_factor = Some(150);
        info.device_scale_factor = Some(100);
        handler.on_connection_info(&info);
        assert_eq!(count.load(Ordering::Acquire), 2);
        assert_eq!(scale.load(Ordering::Relaxed), 150);

        // A client that announced no monitors replaces the earlier count.
        info.client_monitors.clear();
        handler.on_connection_info(&info);
        assert_eq!(count.load(Ordering::Acquire), 0);
    }

    #[test]
    fn test_touch_contact_flags_from_iron_decodes_down_inrange_incontact() {
        use super::{IronTouchFlags, touch_contact_flags_from_iron};
        use crate::input::TouchContactFlags;

        let iron = IronTouchFlags::DOWN | IronTouchFlags::INRANGE | IronTouchFlags::INCONTACT;
        let decoded = touch_contact_flags_from_iron(iron);
        assert_eq!(
            decoded,
            TouchContactFlags {
                down: true,
                update: false,
                up: false,
                in_range: true,
                in_contact: true,
                canceled: false,
            }
        );
    }

    #[test]
    fn test_map_iron_button_matches_evdev_codes() {
        use super::{IronMouseButton, MouseButton, map_iron_button};

        assert_eq!(
            map_iron_button(IronMouseButton::Left),
            (MouseButton::Left, 272)
        );
        assert_eq!(
            map_iron_button(IronMouseButton::Right),
            (MouseButton::Right, 273)
        );
        assert_eq!(
            map_iron_button(IronMouseButton::Middle),
            (MouseButton::Middle, 274)
        );
        // X1/X2 are the extended side buttons (button 4/5), not Left/Right.
        assert_eq!(
            map_iron_button(IronMouseButton::X1),
            (MouseButton::Extra1, 275)
        );
        assert_eq!(
            map_iron_button(IronMouseButton::X2),
            (MouseButton::Extra2, 276)
        );
    }

    #[test]
    fn test_klid_to_layout_str_known_locales() {
        use super::klid_to_layout_str;

        assert_eq!(klid_to_layout_str(0x0409), "us");
        assert_eq!(klid_to_layout_str(0x0809), "uk");
        assert_eq!(klid_to_layout_str(0x0407), "de");
        assert_eq!(klid_to_layout_str(0x040c), "fr");
        assert_eq!(klid_to_layout_str(0x080c), "be");
        assert_eq!(klid_to_layout_str(0x0410), "it");
        assert_eq!(klid_to_layout_str(0x040a), "es");
        assert_eq!(klid_to_layout_str(0x0816), "pt");
    }

    #[test]
    fn test_klid_to_layout_str_unknown_falls_back_to_us() {
        use super::klid_to_layout_str;

        // 0x0412 (Korean) has no scancode-remap table; Korean input arrives as
        // Unicode keyboard events instead, so falling back to "us" is correct.
        assert_eq!(klid_to_layout_str(0x0412), "us");
        assert_eq!(klid_to_layout_str(0), "us");
    }

    #[test]
    fn surrogate_pairs_produce_one_tap_in_either_release_order() {
        use super::{
            IronKeyboardEvent::{UnicodePressed as down, UnicodeReleased as up},
            KeyInput, decode_key,
        };

        let (h, l) = (0xd83d, 0xde42);
        for events in [
            [down(h), up(h), down(l), up(l)],
            [down(h), down(l), up(l), up(h)],
            [down(h), down(l), up(h), up(l)],
        ] {
            let mut high = None;
            let mut keys = events
                .into_iter()
                .filter_map(|event| decode_key(&mut high, event));
            assert!(matches!(keys.next(), Some(KeyInput::Tap('🙂'))));
            assert!(keys.next().is_none());
            assert_eq!(high, None);
        }
    }

    #[test]
    fn broken_pairs_do_not_consume_the_next_key() {
        use super::{
            IronKeyboardEvent::{UnicodePressed as down, UnicodeReleased as up},
            KeyInput, decode_key,
        };

        let mut high = None;
        assert!(decode_key(&mut high, down(0xd800)).is_none());
        assert!(matches!(
            decode_key(&mut high, down(0x4e2d)),
            Some(KeyInput::Key(down(0x4e2d)))
        ));
        assert!(matches!(
            decode_key(&mut high, up(0x4e2d)),
            Some(KeyInput::Key(up(0x4e2d)))
        ));
        assert!(decode_key(&mut high, down(0xde42)).is_none());
        assert!(decode_key(&mut high, down(0xd800)).is_none());
        assert!(decode_key(&mut high, down(0xd83d)).is_none());
        assert!(matches!(
            decode_key(&mut high, down(0xde42)),
            Some(KeyInput::Tap('🙂'))
        ));
    }

    #[test]
    fn test_unicode_to_evdev_ascii() {
        use super::unicode_to_evdev;

        // Space
        assert_eq!(unicode_to_evdev(0x20), Some((57, false)));
        // Lowercase 'a'
        assert_eq!(unicode_to_evdev(0x61), Some((30, false)));
        // Uppercase 'A' (shift)
        assert_eq!(unicode_to_evdev(0x41), Some((30, true)));
        // Digit '0'
        assert_eq!(unicode_to_evdev(0x30), Some((11, false)));
        // Exclamation '!' (shift+1)
        assert_eq!(unicode_to_evdev(0x21), Some((2, true)));
        // Tab
        assert_eq!(unicode_to_evdev(0x09), Some((15, false)));
        // Enter
        assert_eq!(unicode_to_evdev(0x0D), Some((28, false)));
    }

    #[test]
    fn test_unicode_to_evdev_symbols() {
        use super::unicode_to_evdev;

        assert_eq!(unicode_to_evdev(0x2D), Some((12, false))); // '-'
        assert_eq!(unicode_to_evdev(0x5F), Some((12, true))); // '_'
        assert_eq!(unicode_to_evdev(0x3D), Some((13, false))); // '='
        assert_eq!(unicode_to_evdev(0x2B), Some((13, true))); // '+'
        assert_eq!(unicode_to_evdev(0x5B), Some((26, false))); // '['
        assert_eq!(unicode_to_evdev(0x7B), Some((26, true))); // '{'
    }

    #[test]
    fn test_unicode_to_evdev_non_ascii_returns_none() {
        use super::unicode_to_evdev;

        // CJK characters should return None (handled by keysym path)
        assert_eq!(unicode_to_evdev(0x754C), None); // unicode codepoint beyond ASCII
        assert_eq!(unicode_to_evdev(0x4E16), None); // unicode codepoint beyond ASCII
        // Accented characters
        assert_eq!(unicode_to_evdev(0x00E9), None); // 'e' with acute
        // High values
        assert_eq!(unicode_to_evdev(0xD83D), None); // high surrogate
    }

    #[test]
    fn test_unicode_keysym_encoding() {
        // Verify the XKB Unicode keysym formula: 0x01000000 + code_point
        let unicode: u16 = 0x754C;
        let keysym = 0x0100_0000_u32 + u32::from(unicode);
        assert_eq!(keysym, 0x0100_754C);

        let unicode: u16 = 0x4E16;
        let keysym = 0x0100_0000_u32 + u32::from(unicode);
        assert_eq!(keysym, 0x0100_4E16);

        // ASCII 'A' would be 0x01000041, but we use evdev for ASCII
        let unicode: u16 = 0x0041;
        let keysym = 0x0100_0000_u32 + u32::from(unicode);
        assert_eq!(keysym, 0x0100_0041);
    }

    #[test]
    fn test_unicode_full_ascii_coverage() {
        use super::unicode_to_evdev;

        // Every printable ASCII character (0x20-0x7E) should map to something
        for cp in 0x20u16..=0x7E {
            assert!(
                unicode_to_evdev(cp).is_some(),
                "ASCII 0x{:02X} ('{}') should have a mapping",
                cp,
                char::from(cp as u8)
            );
        }
    }
}
