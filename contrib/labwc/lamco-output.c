// SPDX-License-Identifier: GPL-2.0-only
// Built into labwc. The ordinary virtual pointer protocol has no touch events.
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <wlr/interfaces/wlr_touch.h>
#include <wlr/types/wlr_cursor.h>
#include <wlr/types/wlr_output_layout.h>
#include <wlr/types/wlr_security_context_v1.h>
#include "idle.h"
#include "input/cursor.h"
#include "labwc.h"
#include "output-virtual.h"
#include "lamco-output.h"

#define OUTPUT_NAME "LAMCO-1"
#define CONTACT_BASE 0x40000000

struct remote_output {
	struct wlr_output *output;
	struct wl_listener destroy;
	struct wlr_touch touch;
	bool active[256];
};

static uint32_t
now_ms(void)
{
	struct timespec ts;
	clock_gettime(CLOCK_MONOTONIC, &ts);
	return ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

static void
up(struct wl_client *client, struct wl_resource *resource, uint32_t slot)
{
	struct remote_output *remote = wl_resource_get_user_data(resource);
	if (slot < 256 && remote->active[slot]) {
		remote->active[slot] = false;
		struct wlr_touch_up_event event = {
			.touch = &remote->touch, .time_msec = now_ms(),
			.touch_id = CONTACT_BASE + slot,
		};
		wl_signal_emit_mutable(&remote->touch.events.up, &event);
	}
}

static void
frame(struct wl_client *client, struct wl_resource *resource)
{
	struct remote_output *remote = wl_resource_get_user_data(resource);
	if (remote->touch.impl) {
		wl_signal_emit_mutable(&remote->touch.events.frame, &remote->touch);
	}
}

static void
reset(struct wl_client *client, struct wl_resource *resource)
{
	for (uint32_t i = 0; i < 256; i++) {
		up(client, resource, i);
	}
	frame(client, resource);
}

static void
output_gone(struct wl_listener *listener, void *data)
{
	struct remote_output *remote = wl_container_of(listener, remote, destroy);
	wl_list_remove(&listener->link);
	remote->output = NULL;
}

static void
release(struct wl_resource *resource)
{
	struct remote_output *remote = wl_resource_get_user_data(resource);
	if (remote->touch.impl) {
		reset(NULL, resource);
		wlr_touch_finish(&remote->touch);
	}
	if (remote->output) {
		wlr_output_destroy(remote->output);
	}
	free(remote);
}

static void
acquire(struct wl_client *client, struct wl_resource *resource, uint32_t touch)
{
	struct remote_output *remote = wl_resource_get_user_data(resource);
	if (remote->destroy.notify) {
		wl_resource_post_error(resource, 0, "output already acquired");
		return;
	}
	output_virtual_add(OUTPUT_NAME, &remote->output);
	if (!remote->output) {
		wl_resource_post_error(resource, 0, "cannot create " OUTPUT_NAME);
		return;
	}
	remote->destroy.notify = output_gone;
	wl_signal_add(&remote->output->events.destroy, &remote->destroy);
	if (touch) {
		static const struct wlr_touch_impl impl = { .name = "lamco" };
		wlr_touch_init(&remote->touch, &impl, "Lamco touchscreen");
		remote->touch.output_name = strdup(OUTPUT_NAME);
		if (!remote->touch.output_name) {
			wl_client_post_no_memory(client);
			return;
		}
		wl_signal_emit_mutable(&server.backend->events.new_input, &remote->touch.base);
	}
}

static void
move_pointer(struct wl_client *client, struct wl_resource *resource,
		uint32_t x, uint32_t y)
{
	struct remote_output *remote = wl_resource_get_user_data(resource);
	if (!remote->output || !remote->output->enabled || x >= 65536 || y >= 65536) {
		return;
	}
	struct wlr_box box;
	wlr_output_layout_get_box(server.output_layout, remote->output, &box);
	if (box.width && box.height) {
		idle_manager_notify_activity(server.seat.wlr_seat);
		cursor_set_visible(&server.seat, true);
		cursor_emulate_move(&server.seat, NULL,
			box.x + box.width * (x / 65536.0) - server.seat.cursor->x,
			box.y + box.height * (y / 65536.0) - server.seat.cursor->y, now_ms());
	}
}

static void
contact(struct wl_client *client, struct wl_resource *resource,
		uint32_t slot, uint32_t x, uint32_t y)
{
	struct remote_output *remote = wl_resource_get_user_data(resource);
	if (!remote->output || !remote->output->enabled || !remote->touch.impl
			|| slot >= 256 || x >= 65536 || y >= 65536) {
		return;
	}
	struct wlr_touch *touch = &remote->touch;
	if (remote->active[slot]) {
		struct wlr_touch_motion_event event = {
			.touch = touch, .time_msec = now_ms(), .touch_id = CONTACT_BASE + slot,
			.x = x / 65536.0, .y = y / 65536.0,
		};
		wl_signal_emit_mutable(&touch->events.motion, &event);
	} else {
		remote->active[slot] = true;
		struct wlr_touch_down_event event = {
			.touch = touch, .time_msec = now_ms(), .touch_id = CONTACT_BASE + slot,
			.x = x / 65536.0, .y = y / 65536.0,
		};
		wl_signal_emit_mutable(&touch->events.down, &event);
	}
}

static void
destroy(struct wl_client *client, struct wl_resource *resource)
{
	wl_resource_destroy(resource);
}

static void
bind_remote(struct wl_client *client, void *data, uint32_t version, uint32_t id)
{
	static const struct lamco_output_v1_interface requests = {
		.acquire = acquire, .motion = move_pointer, .contact = contact,
		.up = up, .frame = frame, .reset = reset, .destroy = destroy,
	};
	if (wlr_security_context_manager_v1_lookup_client(
			server.security_context_manager_v1, client)) {
		wl_client_post_implementation_error(client, "remote output denied");
		return;
	}
	struct remote_output *remote = calloc(1, sizeof(*remote));
	struct wl_resource *resource = wl_resource_create(client, &lamco_output_v1_interface, 1, id);
	if (!remote || !resource) {
		free(remote);
		wl_client_post_no_memory(client);
		return;
	}
	wl_resource_set_implementation(resource, &requests, remote, release);
}

static void
remote_output_init(void)
{
	const char *enabled = getenv("LABWC_ALLOW_REMOTE_OUTPUT");
	if (enabled && !strcmp(enabled, "1")) {
		wl_global_create(server.wl_display, &lamco_output_v1_interface,
			1, NULL, bind_remote);
	}
}
