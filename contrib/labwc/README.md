# A session-owned output on labwc 0.20.3

This experiment extends the running desktop with a monitor named `LAMCO-1`.
Windows on other monitors stay there. Move a window to the new output or
open one there to use it. The local user and the RDP client share the seat,
keyboard focus and clipboard. This provides no privacy curtain.

## Build

Use a disposable checkout of labwc 0.20.3 with its usual build dependencies
and wayland-scanner. From the root of this fork, with `LABWC` pointing to
that checkout, run

```sh
sh contrib/labwc/prepare.sh "$LABWC"
meson setup "$LABWC/build" "$LABWC"
ninja -C "$LABWC/build" labwc
cargo build --release --bin lamco-rdp-server
```

The script adds a Wayland global to that copy of labwc. It leaves the system
compositor alone. Start the built compositor in a test session with
`LABWC_ALLOW_REMOTE_OUTPUT=1` in its environment. Leave it unset elsewhere.
Unsandboxed clients with access to that Wayland display can request the output
and inject input. Clients with a Wayland security context are refused.

## Connect

Keep the existing authentication and listener settings. Merge these keys
into the corresponding sections of the server configuration.

```toml
[server]
desktop_session = "on-connect"
release_when_idle = true

[capture]
labwc_virtual_output = true

[display]
output_management = true
allow_resize = true
resize_drives_output_mode = true
dpi_aware = true

[input]
enable_touch = true
```

The server uses the embedded portal backend. A missing extension or a busy
output fails the session without a desktop picker. The compositor owns the
output until the Wayland client closes. The server keeps it for the usual
60 seconds after disconnect to allow reconnection. A server exit releases
it immediately.

A client that sends display layouts can change size and scale. A client
that sends RDPEI touch frames gets a touchscreen mapped to this output.
Pointer mode also works. Precision depends on the wheel samples the
client sends. The fractional scrolling change works with stock labwc.

## Check

With another output already active, connect at 1000 × 800. Switch to
720 × 1280 at 200% and then 1280 × 720 at 100%. Check that a fullscreen
Wayland app on `LAMCO-1` sees 360 × 640 and then 1280 × 720 logical pixels.
Move two contacts independently and check for two touch beginnings and
two endings. Scroll slowly on both axes and check the final stop event.
Compare `wlr-randr` before and after the idle timeout, then reconnect.

To opt out, remove `capture.labwc_virtual_output`, restore the previous
input and display settings and use stock labwc.
