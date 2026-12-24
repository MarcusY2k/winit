The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/).

The sections should follow the order `Added`, `Changed`, `Deprecated`,
`Removed`, and `Fixed`.

Platform specific changed should be added to the end of the section and grouped
by platform name. Common API additions should have `, implemented` at the end
for platforms where the API was initially implemented. See the following example
on how to add them:

```md
### Added

- Add `Window::turbo()`, implemented on X11, Wayland, and Web.
- On X11, add `Window::some_rare_api`.
- On X11, add `Window::even_more_rare_api`.
- On Wayland, add `Window::common_api`.
- On Windows, add `Window::some_rare_api`.
```

When the change requires non-trivial amount of work for users to comply
with it, the migration guide should be added below the entry, like:

```md
- Deprecate `Window` creation outside of `EventLoop::run`

  This was done to simply migration in the future. Consider the
  following code:

  // Code snippet.

  To migrate it we should do X, Y, and then Z, for example:

  // Code snippet.

```

The migration guide could reference other migration examples in the current
changelog entry.

## Unreleased

### Added

- On Wayland, add `WindowExtWayland::activate_with_token`, which activates an existing window
  with an activation token obtained elsewhere (e.g. the launcher's), consuming it.
- On Wayland, report `HoveredFile`, `HoveredFileCancelled` and `DroppedFile` for files dragged
  onto a window, through a `wl_data_device` bound for each seat.
- On Wayland, add `ActiveEventLoopExtWayland::clipboard` and `platform::wayland::Clipboard`, which
  read and write text on the clipboard through winit's data device, so toolkits don't need to bind
  a second one.
- On Wayland, add `platform::wayland::Clipboard::start_drag`, which starts a drag out of a window
  from the pointer button held in it. The data is asked for when a program wants it.
- On Wayland, implement `FromStr` for `Theme`, next to its `TryFrom<&str>` implementation.
- On X11, add `WindowExtX11::release_pointer_grab`, which lets another connection grab the pointer
  while a button is held, as a drag out of the window needs.
- On Wayland, report two-finger touchpad `PinchGesture` and `RotationGesture` on compositors that
  support the pointer gestures protocol.

### Changed

- On Wayland, window blur needs the new `wayland-kde-blur` feature, which is off by default and not
  part of `wayland`. Without it, `Window::set_blur` and `WindowAttributes::with_blur` do nothing on
  Wayland. The implicit `wayland-protocols-plasma` feature has been removed; enable
  `wayland-kde-blur` instead.

### Fixed

- On macOS, a `set_fullscreen` call made before the fullscreen transition an earlier one started
  is no longer dropped, so leaving fullscreen right after entering it no longer leaves the window
  fullscreen.
- On macOS, when the window doesn't start a fullscreen transition that `set_fullscreen` asked for
  within a second, `Window::fullscreen` reports the window's real state again, and an exclusive
  display whose window stayed windowed is released, so a change asked for in the meantime no
  longer toggles the window the wrong way. A failed enter also releases an exclusive display and
  puts back the presentation options that `set_fullscreen` changed for a borderless game, except
  while the fullscreen the window was created with is retried. A failed exit keeps the window
  fullscreen in `Window::fullscreen`. After either failure, the change asked for in the meantime
  is made instead of being dropped. A `set_fullscreen` call made while the initial fullscreen
  transition waits to be retried waits for the retry and replaces it, and `set_simple_fullscreen`
  returns `false` while a native fullscreen transition waits to start or runs. Closing the window
  cancels a pending fullscreen timeout or retry. If the enter hadn't finished, closing releases
  any exclusive display captured for it and puts back any presentation options it changed.
- On macOS, closing a window in exclusive fullscreen releases the display it captured and restores
  the display mode. The display stayed captured, in the window's video mode, after the window
  closed. A window that leaves exclusive fullscreen without `set_fullscreen`, such as through the
  Exit Full Screen menu item, also releases the display, and a change to exclusive fullscreen on
  another monitor releases the display of the first one.
- On macOS, a `set_maximized` call made while the window enters fullscreen is applied when it
  leaves fullscreen instead of being replaced by the window's zoom at the start of the
  transition. While the window is fullscreen or a fullscreen transition waits or runs, the last
  `set_maximized` call applies when the window is windowed again, even when it matches the
  window's zoom, and a call made while leaving fullscreen no longer zooms the window during the
  transition. A window created with both `with_fullscreen` and `with_maximized` is maximized when
  it leaves fullscreen. When the window is created with borderless fullscreen on the current
  monitor while it is on no monitor, a later failed fullscreen enter is no longer retried as the
  initial fullscreen.
- On Windows, keys held when a menu opens (the window menu that Alt+Space opens, a menu bar or a
  popup menu) get a synthetic release and the modifiers are cleared, as when the window loses
  focus. The menu takes their key-ups, so Alt and Space stayed pressed after it closed. A key
  whose character was still queued when the window lost focus or a menu opened is no longer
  pressed again by that character after its release.
- On macOS, events queued while another event was handled (a window the app moves or resizes
  in response) are delivered during a live resize, a drag or a modal too, instead of after it
  ends, so the app's other windows follow the resize.
- On Wayland, a window whose frame callback never arrives no longer stops redrawing for good: once
  the callback has been pending for a second on a window that had input, focus or a configure
  since, `RedrawRequested` goes ahead without it. A window that is hidden or suspended keeps
  waiting.
