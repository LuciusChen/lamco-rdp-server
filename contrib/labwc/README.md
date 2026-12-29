# A separate desktop with stock labwc

Lamco starts one labwc process for the lifetime of the server. Its only
output is `WL-1`. Windows on the login desktop stay on that desktop. Both
sessions still run as the same Unix user and can access the same files.

Build the server with `wayland` and `portal-generic` (both enabled by
default). Install labwc on the host. Tested with labwc and wlroots 0.20.3.

Merge these settings into a **separate** server configuration. Keep the
usual listener, certificate and authentication settings.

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

Run in a private runtime directory with its own session bus. For example,
with a Wayland terminal named `foot` installed, from a shell with the
configuration in `remote.toml`:

```sh
(
    set -eu
    unset WAYLAND_SOCKET DISPLAY
    runtime=$(mktemp -d "$XDG_RUNTIME_DIR/lamco.XXXXXXXX")
    trap 'rm -rf -- "$runtime"' EXIT
    export XDG_RUNTIME_DIR="$runtime" WAYLAND_DISPLAY=wayland-0
    export XDG_CURRENT_DESKTOP=labwc:wlroots XDG_SESSION_TYPE=wayland
    export WLR_RENDERER=pixman
    mkdir "$runtime/labwc"
    printf '%s\n' 'foot &' > "$runtime/labwc/autostart"
    dbus-run-session -- lamco-rdp-server -c "$PWD/remote.toml"
)
```

Labwc reads its configuration from `$XDG_RUNTIME_DIR/labwc`. The server
refuses an existing display. It checks the socket owner before attaching
and will not fall back to a desktop picker. With the settings above,
sign-in starts capture and a minute without a client releases it.
Applications remain open for reconnection. Stop Lamco to end the desktop.

The parent supplies a 60 Hz frame clock and a Wayland touchscreen over a
socket pair. It releases shared-memory buffers without reading them.
Capture and pointer input use the existing wlroots protocols. Touch
requires a client sending RDPEI and an application that handles touch.

To check scaling, connect at 1000 × 800, request 720 × 1280 at 200%,
then 1280 × 720 at 100%. A fullscreen Wayland application should see
360 × 640 and then 1280 × 720 logical pixels. Check two independent
contacts in each orientation. Disconnect with both fingers down and
verify both are released before reconnecting.
