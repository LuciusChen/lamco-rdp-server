# Stock labwc

## A separate desktop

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

## One headless output on the login desktop

This mode uses the running labwc instance. Windows stay on their respective
outputs. The outputs share a pointer, keyboard focus, shortcuts and the
session lock. Use this with a trusted client. It does not isolate applications
or prevent other Wayland clients from injecting input.

Use a build with `wayland` and `portal-generic`. Install Python 3, `wlopm`
(with JSON support) and `wtype`. Put `lamco-labwc-seat` on Lamco's PATH.
Start labwc with an explicit runtime symlink to a single, self-contained
configuration file. For example, from the session launcher:

```sh
set -eu
cfg="$XDG_RUNTIME_DIR/lamco-labwc.xml"
if [ ! -L "$cfg" ]; then
    ln -s "$HOME/.config/labwc/rc.xml" "$cfg"
fi
exec labwc -c "$cfg"
```

Reuse the symlink on later starts in the same runtime directory. The helper
checks the compositor's socket and command line before switching this link
to a temporary configuration. Leave F34 and F35 free for `FocusOutput`.

Create the named output once with labwc's `VirtualOutputAdd` action.
For example, put this binding inside `<keyboard>` and press F8 once:

```xml
<keybind key="F8"><action name="VirtualOutputAdd" output_name="Ferry"/></keybind>
```

Place it to the right of the local display without overlap. For a local
screen 1536 logical pixels wide at (0, 0), the initial layout could be:

```sh
wlr-randr --output Ferry --custom-mode 1280x720@60Hz --scale 1 --pos 1536,0
```

Keep the existing NLA username and password. In this configuration
`auth_method = "none"` disables PAM and `security_mode = "hybrid"` requires
NLA. Start Lamco in the same session. Leave `labwc_virtual_output` off.
Use integer output scales. Native touch still requires the separate desktop.

```toml
[server]
desktop_session = "on-connect"
release_when_idle = true
unlock_on_sign_in = false

[security]
auth_method = "none"
security_mode = "hybrid"

[capture]
labwc_exclusive_output = "Ferry"

[display]
monitors = "primary"
output_management = true
allow_resize = true
resize_drives_output_mode = true
dpi_aware = true

[input]
enable_touch = false
```

After sign-in and the first available desktop frame, the helper pauses
libinput devices and powers off other outputs. Click a window on Ferry
before typing. A click on the background can leave keyboard focus elsewhere.
Disconnecting restores local input and the previous power states. Ferry
stays in the layout so its windows survive reconnects. The pointer can
still enter that output locally.

The helper also restores the session on pipe closure or six seconds without
a server heartbeat. A lost network connection must first time out in RDP or
TCP. Keep a separate recovery shell during testing. If the helper itself is
killed during takeover, restore the link and power from the same session
environment, substituting your actual local output name:

```sh
ln -sfn "$HOME/.config/labwc/rc.xml" "$XDG_RUNTIME_DIR/lamco-labwc.xml"
labwc --reconfigure
wlopm --on eDP-1
```

Check `wlopm` after rotating and disconnecting. On the headless test backend,
`wlr-randr` sometimes continued to report the local output as disabled after
its image and input had returned.
