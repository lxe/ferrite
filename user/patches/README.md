# Ferrite OS Userland Patches

Reproducible patch series applied to upstream Wayland compositor components for Ferrite OS.

## `wlroots` (`0.20.2`)

- [`wlroots/0001-ferrite-scene-squircle-clip.patch`](wlroots/0001-ferrite-scene-squircle-clip.patch):
  - Appends ABI-compatible quartic squircle (`u^4 + v^4 = 1`) corner clipping fields to `wlr_scene_buffer` and `wlr_render_texture_options`, exposed via `wlr_scene_buffer_set_corner_radius()`.
  - Subtracts clipped corner quadrants from scene opaque regions so wallpaper and compositor drop shadows always render cleanly behind rounded corners, and disables direct scanout while corners are active (fullscreen/maximized windows still scan out directly).
  - Implements analytical antialiased SDF squircle clipping in GLES2 (`tex_rgba.frag`, `tex_rgbx.frag`, `tex_external.frag` — pure GLSL ES 2.0, zero `pow()`) and cached per-corner `PIXMAN_a8` masking in Pixman (zero overhead on interior pixels).

## `labwc` (`0.20.3`)

- [`labwc/0001-ferrite-squircle-corners-and-shadows.patch`](labwc/0001-ferrite-squircle-corners-and-shadows.patch):
  - Replaces circular titlebar corner arcs with the exact same quartic squircle (`u^4 + v^4 = 1`, `R = round(cornerRadius * 1.35)`).
  - Adds transparent 1px squircle border corner rings on a non-interactive overlay above `view->content_tree` for bottom corners on full-SSD windows (`foot`, `thunar`) and all 4 corners on border-only windows (`helium`, `antigravity`).
  - Clips view content buffers via `wlr_scene_buffer_set_corner_radius()` using exact view-relative envelopes so multi-subsurface clients clip cleanly at outer window corners only.
  - Updates drop shadow corner cutouts (`shadow_corner_gradient`) to match the quartic squircle silhouette on all 4 corners.

## Building & Installing

```bash
./scripts/build-patched-labwc.sh --destdir /mnt/ferrite-p5
```

Installs `/usr/local/lib/libwlroots-0.20.so` and `/usr/local/bin/labwc` (linked with `-Wl,-rpath,/usr/local/lib`, taking precedence over `/usr/bin/labwc` via `PATH`).
