#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>
#include <wayland-client.h>

#include "virtual-keyboard-unstable-v1-client-protocol.h"

typedef struct {
    struct wl_display *display;
    struct wl_registry *registry;
    struct wl_seat *seat;
    struct zwp_virtual_keyboard_manager_v1 *vk_mgr;
    struct zwp_virtual_keyboard_v1 *vk;
} VkbHandle;

static void reg_global(void *data, struct wl_registry *reg, uint32_t name,
                       const char *iface, uint32_t version) {
    VkbHandle *h = (VkbHandle *)data;
    if (strcmp(iface, wl_seat_interface.name) == 0 && !h->seat) {
        h->seat = wl_registry_bind(reg, name, &wl_seat_interface, version < 7 ? version : 7);
    } else if (strcmp(iface, zwp_virtual_keyboard_manager_v1_interface.name) == 0 && !h->vk_mgr) {
        h->vk_mgr = wl_registry_bind(reg, name, &zwp_virtual_keyboard_manager_v1_interface, 1);
    }
}

static void reg_remove(void *data, struct wl_registry *reg, uint32_t name) {
    (void)data; (void)reg; (void)name;
}

static const struct wl_registry_listener reg_listener = {
    .global = reg_global,
    .global_remove = reg_remove,
};

VkbHandle *vkb_connect(void) {
    VkbHandle *h = calloc(1, sizeof(VkbHandle));
    if (!h) return NULL;
    h->display = wl_display_connect(NULL);
    if (!h->display) {
        free(h);
        return NULL;
    }
    h->registry = wl_display_get_registry(h->display);
    wl_registry_add_listener(h->registry, &reg_listener, h);
    wl_display_roundtrip(h->display);
    if (!h->seat || !h->vk_mgr) {
        if (h->vk_mgr) zwp_virtual_keyboard_manager_v1_destroy(h->vk_mgr);
        if (h->seat) wl_seat_destroy(h->seat);
        wl_registry_destroy(h->registry);
        wl_display_disconnect(h->display);
        free(h);
        return NULL;
    }
    h->vk = zwp_virtual_keyboard_manager_v1_create_virtual_keyboard(h->vk_mgr, h->seat);
    wl_display_roundtrip(h->display);
    if (!h->vk) {
        zwp_virtual_keyboard_manager_v1_destroy(h->vk_mgr);
        wl_seat_destroy(h->seat);
        wl_registry_destroy(h->registry);
        wl_display_disconnect(h->display);
        free(h);
        return NULL;
    }
    return h;
}

int vkb_set_keymap(VkbHandle *h, const char *keymap_str, size_t len) {
    if (!h || !h->vk || !keymap_str || len == 0) return -1;
    int fd = memfd_create("ferrite-vkb-keymap", MFD_CLOEXEC);
    if (fd < 0) return -1;
    // XKB keymap passed over Wayland includes trailing NUL byte.
    size_t total = len + 1;
    if (ftruncate(fd, (off_t)total) < 0) {
        close(fd);
        return -1;
    }
    void *map = mmap(NULL, total, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (map == MAP_FAILED) {
        close(fd);
        return -1;
    }
    memcpy(map, keymap_str, len);
    ((char *)map)[len] = '\0';
    munmap(map, total);

    zwp_virtual_keyboard_v1_keymap(h->vk, WL_KEYBOARD_KEYMAP_FORMAT_XKB_V1, fd, (uint32_t)total);
    close(fd);
    return wl_display_roundtrip(h->display) < 0 ? -1 : 0;
}

int vkb_key(VkbHandle *h, uint32_t time_ms, uint32_t key, uint32_t state) {
    if (!h || !h->vk) return -1;
    zwp_virtual_keyboard_v1_key(h->vk, time_ms, key, state);
    return wl_display_flush(h->display) < 0 ? -1 : 0;
}

int vkb_modifiers(VkbHandle *h, uint32_t depressed, uint32_t latched, uint32_t locked, uint32_t group) {
    if (!h || !h->vk) return -1;
    zwp_virtual_keyboard_v1_modifiers(h->vk, depressed, latched, locked, group);
    return wl_display_flush(h->display) < 0 ? -1 : 0;
}

int vkb_roundtrip(VkbHandle *h) {
    if (!h || !h->display) return -1;
    return wl_display_roundtrip(h->display) < 0 ? -1 : 0;
}

void vkb_disconnect(VkbHandle *h) {
    if (!h) return;
    if (h->vk) zwp_virtual_keyboard_v1_destroy(h->vk);
    if (h->vk_mgr) zwp_virtual_keyboard_manager_v1_destroy(h->vk_mgr);
    if (h->seat) wl_seat_destroy(h->seat);
    if (h->registry) wl_registry_destroy(h->registry);
    if (h->display) {
        wl_display_roundtrip(h->display);
        wl_display_disconnect(h->display);
    }
    free(h);
}
