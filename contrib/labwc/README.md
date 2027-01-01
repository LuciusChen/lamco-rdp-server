# A separate desktop with stock labwc

To keep applications open when restarting Lamco, use the
[headless session](#restart-lamco-without-closing-applications) below.

## Native touch and client scaling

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

## Restart Lamco without closing applications

[headless-session](headless-session) runs a command on a separate labwc
desktop. Restarting Lamco leaves applications open on `HEADLESS-1`.
Both desktops share the same Unix account. The private session bus has
no service activation, so a failed capture cannot start a desktop picker.

Install `wlr-randr`, `dbus-run-session` and `setsid` alongside labwc.
Use the same build and a separate `headless.toml` with the usual listener,
certificate and authentication settings.

```toml
[server]
desktop_session = "at-start"
release_when_idle = false
unlock_on_sign_in = false

[capture]
labwc_virtual_output = false

[display]
output_management = true
allow_resize = true
resize_drives_output_mode = true
dpi_aware = false

[input]
enable_touch = false

[audio]
enabled = false

[audio_input]
enabled = false

[clipboard]
enabled = false
```

Capture starts before the first connection so the client can request
resolution changes. Set the scale on the host and use keyboard and
pointer input. The restart test kept an unsaved Emacs buffer open with
audio and clipboard disabled.

The example uses `foot`. Connect, type in the remote terminal, then press
Enter in the terminal that started the session. Reconnect to the same window.
Ctrl-D at the prompt sends SIGTERM to the session's process group.
Processes that leave the group or ignore SIGTERM may stay running.

```sh
contrib/labwc/headless-session sh -c '
    wlr-randr --output HEADLESS-1 --custom-mode 2202x1179@60Hz --scale 1.5 || exit 1
    foot &
    while :; do
        lamco-rdp-server -c ./headless.toml &
        server=$!
        printf "Enter to restart Lamco, Ctrl-D to end the desktop\n"
        read -r reply || exit 0
        kill "$server" || :
        wait "$server" || :
    done
'
```
