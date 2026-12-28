#!/bin/sh
# Apply to a disposable labwc 0.20.3 source tree before building it.
set -eu
src=$(cd "${1:?pass a labwc source directory}/src" && pwd)
cd "$(dirname "$0")"
grep -q '^#include "labwc.h"' "$src/server.c"
grep -q '^[[:space:]]*seat_init();' "$src/server.c"
wayland-scanner server-header lamco-output-v1.xml "$src/lamco-output.h"
wayland-scanner private-code lamco-output-v1.xml "$src/lamco-output-protocol.c"
cp lamco-output.c "$src/"
if ! grep -q 'lamco-output.c' "$src/server.c"; then
    sed -i '/^#include "labwc.h"/a #include "lamco-output-protocol.c"\n#include "lamco-output.c"
    /^[[:space:]]*seat_init();/a\	remote_output_init();
    ' "$src/server.c"
fi
