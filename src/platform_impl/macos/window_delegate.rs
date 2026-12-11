#![allow(clippy::unnecessary_cast)]
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr;
use std::sync::{Arc, Mutex};

use core_graphics::display::{CGDisplay, CGPoint};
use monitor::VideoModeHandle;
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{declare_class, msg_send_id, mutability, sel, ClassType, DeclaredClass};
use objc2_app_kit::{
    NSAppKitVersionNumber, NSAppKitVersionNumber10_12, NSAppearance, NSAppearanceCustomization,
    NSAppearanceNameAqua, NSApplication, NSApplicationPresentationOptions, NSBackingStoreType,
    NSColor, NSDraggingDestination, NSFilenamesPboardType, NSPasteboard,
    NSRequestUserAttentionType, NSScreen, NSView, NSWindowButton, NSWindowDelegate,
    NSWindowFullScreenButton, NSWindowLevel, NSWindowOcclusionState, NSWindowOrderingMode,
    NSWindowSharingType, NSWindowStyleMask, NSWindowTabbingMode, NSWindowTitleVisibility,
};
use objc2_foundation::{
    ns_string, CGFloat, MainThreadMarker, NSArray, NSCopying, NSDictionary, NSKeyValueChangeKey,
    NSKeyValueChangeNewKey, NSKeyValueChangeOldKey, NSKeyValueObservingOptions, NSObject,
    NSObjectNSDelayedPerforming, NSObjectNSKeyValueObserverRegistration, NSObjectProtocol, NSPoint,
    NSRect, NSSize, NSString,
};
use tracing::{trace, warn};

use super::app_state::ApplicationDelegate;
use super::cursor::cursor_from_icon;
use super::monitor::{self, flip_window_screen_coordinates, get_display_id};
use super::observer::RunLoop;
use super::view::WinitView;
use super::window::WinitWindow;
use super::{ffi, Fullscreen, MonitorHandle, OsError, WindowId};
use crate::dpi::{LogicalPosition, LogicalSize, PhysicalPosition, PhysicalSize, Position, Size};
use crate::error::{ExternalError, NotSupportedError, OsError as RootOsError};
use crate::event::{InnerSizeWriter, WindowEvent};
use crate::platform::macos::{ImeDeleteSurrounding, OptionAsAlt, WindowExtMacOS};
use crate::window::{
    Cursor, CursorGrabMode, Icon, ImePurpose, ResizeDirection, Theme, UserAttentionType,
    WindowAttributes, WindowButtons, WindowLevel,
};

#[derive(Clone, Debug)]
pub struct PlatformSpecificWindowAttributes {
    pub movable_by_window_background: bool,
    pub titlebar_transparent: bool,
    pub title_hidden: bool,
    pub titlebar_hidden: bool,
    pub titlebar_buttons_hidden: bool,
    pub fullsize_content_view: bool,
    pub disallow_hidpi: bool,
    pub has_shadow: bool,
    pub accepts_first_mouse: bool,
    pub tabbing_identifier: Option<String>,
    pub option_as_alt: OptionAsAlt,
    pub borderless_game: bool,
}

impl Default for PlatformSpecificWindowAttributes {
    #[inline]
    fn default() -> Self {
        Self {
            movable_by_window_background: false,
            titlebar_transparent: false,
            title_hidden: false,
            titlebar_hidden: false,
            titlebar_buttons_hidden: false,
            fullsize_content_view: false,
            disallow_hidpi: false,
            has_shadow: true,
            accepts_first_mouse: true,
            tabbing_identifier: None,
            option_as_alt: Default::default(),
            borderless_game: false,
        }
    }
}

/// A `toggleFullScreen:` that `set_fullscreen` sent, with what it needs to undo the change when
/// the window doesn't make the transition. An exit from exclusive fullscreen that
/// `set_fullscreen` didn't ask for is recorded the same way, already started
/// (`native_exit_toggle`), with the state it left as `previous`.
#[derive(Debug)]
struct FullscreenToggle {
    /// `fullscreen` before `set_fullscreen` changed it for this toggle.
    previous: Option<Fullscreen>,
    /// The application's presentation options before `set_fullscreen` changed them for this
    /// toggle, if it changed them.
    presentation_options: Option<NSApplicationPresentationOptions>,
    /// Set when the transition the toggle asked for starts.
    started: bool,
}

/// The `toggleFullScreen:` that `set_fullscreen` sent last, or the scheduled retry of the
/// initial fullscreen, until the transition ends, fails, or doesn't start in time.
#[derive(Debug, Default)]
struct FullscreenToggleState(RefCell<Option<FullscreenToggle>>);

impl FullscreenToggleState {
    /// Records `toggle`, schedules its timeout or retry, then sends it (`send` does nothing for
    /// a retry). A transition notification that AppKit delivers while `send` runs finds the
    /// toggle already recorded.
    fn send(&self, toggle: FullscreenToggle, schedule: impl FnOnce(), send: impl FnOnce()) {
        self.0.replace(Some(toggle));
        schedule();
        send();
    }

    /// Whether a sent toggle's transition hasn't started yet, or a scheduled retry hasn't run.
    /// AppKit drops another `toggleFullScreen:` sent in that time.
    fn is_waiting(&self) -> bool {
        self.0.borrow().as_ref().is_some_and(|toggle| !toggle.started)
    }

    /// Marks the transition of the waiting toggle as started. Returns whether a toggle was
    /// waiting, so that its timeout can be canceled.
    fn start(&self) -> bool {
        match self.0.borrow_mut().as_mut() {
            Some(toggle) if !toggle.started => {
                toggle.started = true;
                true
            },
            _ => false,
        }
    }

    /// Removes the toggle when its transition ends or fails, started or not.
    fn finish(&self) -> Option<FullscreenToggle> {
        self.0.take()
    }

    /// Removes the toggle when its timeout fires, if its transition hasn't started.
    fn time_out(&self) -> Option<FullscreenToggle> {
        if self.is_waiting() {
            self.0.take()
        } else {
            None
        }
    }

    /// Whether a toggle or a retry is recorded, started or not.
    fn is_recorded(&self) -> bool {
        self.0.borrow().is_some()
    }
}

/// Whether the fullscreen the window was created with (`requested`) is still being entered after
/// `set_fullscreen` ran for it. `set_fullscreen` returns without sending a toggle when it can't
/// enter fullscreen, for example borderless fullscreen on the current monitor while the window is
/// on no monitor. A later failed enter is then not retried as the initial fullscreen.
fn initial_fullscreen_sent(requested: bool, toggle: &FullscreenToggleState) -> bool {
    requested && toggle.is_recorded()
}

/// The maximized state that `windowWillEnterFullScreen:` records for the exit. When
/// `set_fullscreen` recorded the fullscreen state (`fullscreen_recorded`), it recorded the
/// window's zoom before it sent the toggle, and `set_maximized` changes that state while the
/// enter waits, so `recorded` is kept. Otherwise the enter came from the window's fullscreen
/// button or menu item, and the window's zoom (`is_zoomed`) is recorded.
fn maximized_on_enter(
    fullscreen_recorded: bool,
    recorded: bool,
    is_zoomed: impl FnOnce() -> bool,
) -> bool {
    if fullscreen_recorded {
        recorded
    } else {
        is_zoomed()
    }
}

/// What `set_maximized` does with the state asked for.
#[derive(Debug, PartialEq)]
enum MaximizeAction {
    /// Record the state for `restore_state_from_fullscreen`, without zooming the window.
    Record,
    /// Zoom or unzoom the window.
    Zoom,
    /// Nothing: the window's zoom already matches.
    Keep,
}

/// While the window is fullscreen or a native transition waits or runs (`fullscreen_pending`),
/// `set_maximized` records the state to restore when the window leaves fullscreen or an enter is
/// undone, even when it matches the window's zoom, so a later call replaces an earlier one.
/// Otherwise it zooms the window when the window's zoom (`is_zoomed`) differs from `maximized`.
fn maximize_action(
    fullscreen_pending: bool,
    maximized: bool,
    is_zoomed: impl FnOnce() -> bool,
) -> MaximizeAction {
    if fullscreen_pending {
        MaximizeAction::Record
    } else if is_zoomed() == maximized {
        MaximizeAction::Keep
    } else {
        MaximizeAction::Zoom
    }
}

/// Returns whether a fullscreen change must wait for a pending or running native transition.
fn fullscreen_change_must_wait(
    in_fullscreen_transition: bool,
    toggle: &FullscreenToggleState,
) -> bool {
    in_fullscreen_transition || toggle.is_waiting()
}

/// Whether `set_maximized` records the state for `restore_state_from_fullscreen` instead of
/// zooming the window: while a fullscreen state is recorded (`fullscreen_recorded`), and while a
/// native transition waits or runs. `set_fullscreen` clears the recorded state before it sends
/// the toggle out of fullscreen, so the exit is pending only in `toggle` and
/// `in_fullscreen_transition`.
fn fullscreen_pending(
    fullscreen_recorded: bool,
    in_fullscreen_transition: bool,
    toggle: &FullscreenToggleState,
) -> bool {
    fullscreen_recorded || fullscreen_change_must_wait(in_fullscreen_transition, toggle)
}

/// Where a toggle whose transition didn't start in time left the window.
#[derive(Debug, PartialEq)]
enum UnstartedToggle {
    /// The window is fullscreen, as the toggle asked.
    Entered,
    /// The window is windowed, as the toggle asked, but `windowDidExitFullScreen:` didn't
    /// restore its state.
    Exited,
    /// The window is still windowed: the toggle into fullscreen was ignored.
    EnterIgnored,
    /// The window is still fullscreen: the toggle out of fullscreen was ignored. Holds the
    /// fullscreen state the window was in before the toggle.
    ExitIgnored(Option<Fullscreen>),
}

/// What follows a failed or replaced transition into fullscreen.
#[derive(Debug, PartialEq)]
enum AfterFailedEnter {
    /// Send the initial fullscreen toggle again after a delay.
    Retry,
    /// Undo the enter, stop retrying the initial fullscreen, and make the waiting change, if
    /// any.
    Abandon,
}

/// Only the fullscreen that the window was created with is retried, and only while no other
/// change waits.
fn after_failed_enter(initial_fullscreen: bool, change_waits: bool) -> AfterFailedEnter {
    if initial_fullscreen && !change_waits {
        AfterFailedEnter::Retry
    } else {
        AfterFailedEnter::Abandon
    }
}

/// The fullscreen state a window stays in when a transition out of fullscreen didn't happen.
#[derive(Debug, PartialEq)]
enum FullscreenAfterFailedExit {
    /// Borderless fullscreen on the monitor it was on before.
    KeepBorderless(Option<MonitorHandle>),
    /// Borderless fullscreen on the window's current monitor. `restore_presentation_options` is
    /// set when an exclusive display was released, so the borderless presentation options are
    /// put back.
    UseCurrentMonitor { restore_presentation_options: bool },
}

/// Maps the fullscreen state before `set_fullscreen` asked for the exit (`previous`) to the
/// state the window stays in.
fn fullscreen_after_failed_exit(previous: Option<Fullscreen>) -> FullscreenAfterFailedExit {
    match previous {
        Some(Fullscreen::Borderless(monitor)) => FullscreenAfterFailedExit::KeepBorderless(monitor),
        Some(Fullscreen::Exclusive(_)) => {
            FullscreenAfterFailedExit::UseCurrentMonitor { restore_presentation_options: true }
        },
        None => {
            FullscreenAfterFailedExit::UseCurrentMonitor { restore_presentation_options: false }
        },
    }
}

/// Compares `fullscreen`, which `set_fullscreen` set before sending the toggle, with whether the
/// window is fullscreen now.
fn unstarted_toggle(
    fullscreen: Option<&Fullscreen>,
    previous: Option<Fullscreen>,
    window_is_fullscreen: bool,
) -> UnstartedToggle {
    match (fullscreen.is_some(), window_is_fullscreen) {
        (true, true) => UnstartedToggle::Entered,
        (false, false) => UnstartedToggle::Exited,
        (true, false) => UnstartedToggle::EnterIgnored,
        (false, true) => UnstartedToggle::ExitIgnored(previous),
    }
}

/// The kind of fullscreen state recorded in `fullscreen`.
#[derive(Clone, Copy, Debug, PartialEq)]
enum RecordedFullscreen {
    Windowed,
    Borderless,
    Exclusive,
}

impl RecordedFullscreen {
    fn of(fullscreen: Option<&Fullscreen>) -> Self {
        match fullscreen {
            None => Self::Windowed,
            Some(Fullscreen::Borderless(_)) => Self::Borderless,
            Some(Fullscreen::Exclusive(_)) => Self::Exclusive,
        }
    }
}

/// Returns whether the window releases an exclusive display when its transition out of
/// fullscreen starts. `set_fullscreen` releases the display and records the window as windowed
/// before it asks for the exit, so a window still recorded as exclusive is leaving fullscreen
/// another way, such as the Exit Full Screen menu item.
fn exit_releases_exclusive_display(recorded: RecordedFullscreen) -> bool {
    recorded == RecordedFullscreen::Exclusive
}

/// Returns the toggle recorded for an exit from `previous` that `set_fullscreen` didn't ask for.
/// Its transition has started, so it doesn't time out, and a failed exit finds `previous`.
fn native_exit_toggle(previous: Option<Fullscreen>) -> FullscreenToggle {
    FullscreenToggle { previous, presentation_options: None, started: true }
}

/// Returns the monitor whose display a change from exclusive fullscreen on `old` to exclusive
/// fullscreen on `new` releases: `old`, when it is another monitor. A video mode change on the
/// same monitor keeps the display captured.
fn exclusive_monitor_to_release<M: PartialEq>(old: Option<M>, new: &M) -> Option<M> {
    old.filter(|old| old != new)
}

/// What a closing window undoes outside itself of its fullscreen state.
#[derive(Debug, PartialEq)]
enum FullscreenCleanupOnClose {
    /// An enter waits, runs or waits to be retried: undo it, putting back the presentation
    /// options it changed, if it changed them.
    UndoEnter(Option<NSApplicationPresentationOptions>),
    /// The window is in exclusive fullscreen: release the display it captured.
    ReleaseDisplay,
}

/// Returns what the window undoes when it closes, given the toggle that was waiting, running or
/// waiting to be retried (`toggle`) and the fullscreen state recorded (`recorded`). Undoing an
/// enter also releases an exclusive display, so the display is released once.
fn fullscreen_cleanup_on_close(
    toggle: Option<FullscreenToggle>,
    recorded: RecordedFullscreen,
) -> Option<FullscreenCleanupOnClose> {
    let enter = toggle
        .filter(|toggle| recorded != RecordedFullscreen::Windowed && toggle.previous.is_none());
    match enter {
        Some(toggle) => Some(FullscreenCleanupOnClose::UndoEnter(toggle.presentation_options)),
        None if recorded == RecordedFullscreen::Exclusive => {
            Some(FullscreenCleanupOnClose::ReleaseDisplay)
        },
        None => None,
    }
}

#[derive(Debug)]
pub(crate) struct State {
    /// Strong reference to the global application state.
    app_delegate: Retained<ApplicationDelegate>,

    window: Retained<WinitWindow>,

    // During `windowDidResize`, we use this to only send Moved if the position changed.
    //
    // This is expressed in desktop coordinates, and flipped to match Winit's coordinate system.
    previous_position: Cell<NSPoint>,

    // Used to prevent redundant events.
    previous_scale_factor: Cell<f64>,

    /// The current resize increments for the window content.
    resize_increments: Cell<NSSize>,
    /// Whether the window is showing decorations.
    decorations: Cell<bool>,
    resizable: Cell<bool>,
    maximized: Cell<bool>,

    /// Presentation options saved before entering `set_simple_fullscreen`, and
    /// restored upon exiting it. Also used when transitioning from Borderless to
    /// Exclusive fullscreen in `set_fullscreen` because we need to disable the menu
    /// bar in exclusive fullscreen but want to restore the original options when
    /// transitioning back to borderless fullscreen.
    save_presentation_opts: Cell<Option<NSApplicationPresentationOptions>>,
    // This is set when WindowAttributes::with_fullscreen was set and the
    // initial `set_fullscreen` sent a toggle, until that fullscreen is entered
    // or given up, see comments of `window_did_fail_to_enter_fullscreen`
    initial_fullscreen: Cell<bool>,
    /// This field tracks the current fullscreen state of the window
    /// (as seen by `WindowDelegate`).
    fullscreen: RefCell<Option<Fullscreen>>,
    // If it is attempted to toggle fullscreen when in_fullscreen_transition is true,
    // Set target_fullscreen and do after fullscreen transition is end.
    target_fullscreen: RefCell<Option<Option<Fullscreen>>>,
    // This is true between windowWillEnterFullScreen and windowDidEnterFullScreen
    // or windowWillExitFullScreen and windowDidExitFullScreen.
    // We must not toggle fullscreen when this is true.
    in_fullscreen_transition: Cell<bool>,
    // The `toggleFullScreen:` that `set_fullscreen` sent last. Until the transition it asked for
    // starts (`windowWillEnterFullScreen` or `windowWillExitFullScreen`) or fails to, AppKit
    // drops a second `toggleFullScreen:`, so a change asked for then waits in
    // `target_fullscreen`, as during a transition. Also holds an exit from exclusive fullscreen
    // that `set_fullscreen` didn't ask for, until it ends or fails.
    fullscreen_toggle: FullscreenToggleState,
    standard_frame: Cell<Option<NSRect>>,
    is_simple_fullscreen: Cell<bool>,
    saved_style: Cell<Option<NSWindowStyleMask>>,
    is_borderless_game: Cell<bool>,
}

declare_class!(
    pub(crate) struct WindowDelegate;

    unsafe impl ClassType for WindowDelegate {
        type Super = NSObject;
        type Mutability = mutability::MainThreadOnly;
        const NAME: &'static str = "WinitWindowDelegate";
    }

    impl DeclaredClass for WindowDelegate {
        type Ivars = State;
    }

    unsafe impl NSObjectProtocol for WindowDelegate {}

    unsafe impl NSWindowDelegate for WindowDelegate {
        #[method(windowShouldClose:)]
        fn window_should_close(&self, _: Option<&AnyObject>) -> bool {
            trace_scope!("windowShouldClose:");
            self.queue_event(WindowEvent::CloseRequested);
            false
        }

        #[method(windowWillClose:)]
        fn window_will_close(&self, _: Option<&AnyObject>) {
            trace_scope!("windowWillClose:");
            self.view().invalidate_ime_reset_requests();
            // Cancel the pending fullscreen timeout or retry.
            let toggle = self.finish_fullscreen_toggle();
            self.ivars().target_fullscreen.replace(None);
            let recorded = RecordedFullscreen::of(self.ivars().fullscreen.borrow().as_ref());
            if let Some(cleanup) = fullscreen_cleanup_on_close(toggle, recorded) {
                match cleanup {
                    FullscreenCleanupOnClose::UndoEnter(presentation_options) => {
                        self.undo_fullscreen_enter(presentation_options);
                    },
                    FullscreenCleanupOnClose::ReleaseDisplay => {
                        let fullscreen = self.ivars().fullscreen.borrow().clone();
                        if let Some(Fullscreen::Exclusive(video_mode)) = fullscreen {
                            restore_and_release_display(&video_mode.monitor());
                        }
                    },
                }
                // A later `set_fullscreen` on the closed window doesn't release the display again.
                self.ivars().fullscreen.replace(None);
            }
            // `setDelegate:` retains the previous value and then autoreleases it
            autoreleasepool(|_| {
                // Since El Capitan, we need to be careful that delegate methods can't
                // be called after the window closes.
                self.window().setDelegate(None);
            });
            self.queue_event(WindowEvent::Destroyed);
        }

        #[method(windowDidResize:)]
        fn window_did_resize(&self, _: Option<&AnyObject>) {
            trace_scope!("windowDidResize:");
            // NOTE: WindowEvent::Resized is reported in frameDidChange.
            self.emit_move_event();
        }

        #[method(windowWillStartLiveResize:)]
        fn window_will_start_live_resize(&self, _: Option<&AnyObject>) {
            trace_scope!("windowWillStartLiveResize:");

            let increments = self.ivars().resize_increments.get();
            self.set_resize_increments_inner(increments);
        }

        #[method(windowDidEndLiveResize:)]
        fn window_did_end_live_resize(&self, _: Option<&AnyObject>) {
            trace_scope!("windowDidEndLiveResize:");
            self.set_resize_increments_inner(NSSize::new(1., 1.));
        }

        // This won't be triggered if the move was part of a resize.
        #[method(windowDidMove:)]
        fn window_did_move(&self, _: Option<&AnyObject>) {
            trace_scope!("windowDidMove:");
            self.emit_move_event();
        }

        #[method(windowDidChangeBackingProperties:)]
        fn window_did_change_backing_properties(&self, _: Option<&AnyObject>) {
            trace_scope!("windowDidChangeBackingProperties:");
            let scale_factor = self.scale_factor();
            if scale_factor == self.ivars().previous_scale_factor.get() {
                return;
            };
            self.ivars().previous_scale_factor.set(scale_factor);

            let mtm = MainThreadMarker::from(self);
            let this = self.retain();
            RunLoop::main(mtm).queue_closure(move || {
                this.handle_scale_factor_changed(scale_factor);
            });
        }

        #[method(windowDidBecomeKey:)]
        fn window_did_become_key(&self, _: Option<&AnyObject>) {
            trace_scope!("windowDidBecomeKey:");
            // TODO: center the cursor if the window had mouse grab when it
            // lost focus
            self.queue_event(WindowEvent::Focused(true));
        }

        #[method(windowDidResignKey:)]
        fn window_did_resign_key(&self, _: Option<&AnyObject>) {
            trace_scope!("windowDidResignKey:");
            // It happens rather often, e.g. when the user is Cmd+Tabbing, that the
            // NSWindowDelegate will receive a didResignKey event despite no event
            // being received when the modifiers are released.  This is because
            // flagsChanged events are received by the NSView instead of the
            // NSWindowDelegate, and as a result a tracked modifiers state can quite
            // easily fall out of synchrony with reality.  This requires us to emit
            // a synthetic ModifiersChanged event when we lose focus.
            self.view().reset_modifiers();

            self.queue_event(WindowEvent::Focused(false));
        }

        /// Invoked when before enter fullscreen
        #[method(windowWillEnterFullScreen:)]
        fn window_will_enter_fullscreen(&self, _: Option<&AnyObject>) {
            trace_scope!("windowWillEnterFullScreen:");

            let fullscreen_recorded = self.ivars().fullscreen.borrow().is_some();
            let maximized = maximized_on_enter(fullscreen_recorded, self.ivars().maximized.get(), || {
                self.is_zoomed()
            });
            self.ivars().maximized.set(maximized);
            let mut fullscreen = self.ivars().fullscreen.borrow_mut();
            match &*fullscreen {
                // Exclusive mode sets the state in `set_fullscreen` as the user
                // can't enter exclusive mode by other means (like the
                // fullscreen button on the window decorations)
                Some(Fullscreen::Exclusive(_)) => (),
                // `window_will_enter_fullscreen` was triggered and we're already
                // in fullscreen, so we must've reached here by `set_fullscreen`
                // as it updates the state
                Some(Fullscreen::Borderless(_)) => (),
                // Otherwise, we must've reached fullscreen by the user clicking
                // on the green fullscreen button. Update state!
                None => {
                    let current_monitor = self.current_monitor_inner();
                    *fullscreen = Some(Fullscreen::Borderless(current_monitor));
                },
            }
            drop(fullscreen);
            self.fullscreen_toggle_started();
            self.ivars().in_fullscreen_transition.set(true);
        }

        /// Invoked when before exit fullscreen
        #[method(windowWillExitFullScreen:)]
        fn window_will_exit_fullscreen(&self, _: Option<&AnyObject>) {
            trace_scope!("windowWillExitFullScreen:");

            let fullscreen = self.ivars().fullscreen.borrow().clone();
            if exit_releases_exclusive_display(RecordedFullscreen::of(fullscreen.as_ref())) {
                if let Some(Fullscreen::Exclusive(video_mode)) = &fullscreen {
                    restore_and_release_display(&video_mode.monitor());
                    self.window().setLevel(ffi::kCGNormalWindowLevel as NSWindowLevel);
                    // Record the exit as `set_fullscreen` records its own, so that a failed exit
                    // keeps the window in borderless fullscreen with borderless presentation
                    // options, and closing during the exit doesn't release the display again.
                    self.ivars().fullscreen.replace(None);
                    self.ivars().fullscreen_toggle.send(native_exit_toggle(fullscreen), || (), || ());
                }
            }
            self.fullscreen_toggle_started();
            self.ivars().in_fullscreen_transition.set(true);
        }

        #[method(window:willUseFullScreenPresentationOptions:)]
        fn window_will_use_fullscreen_presentation_options(
            &self,
            _: Option<&AnyObject>,
            proposed_options: NSApplicationPresentationOptions,
        ) -> NSApplicationPresentationOptions {
            trace_scope!("window:willUseFullScreenPresentationOptions:");
            // Generally, games will want to disable the menu bar and the dock. Ideally,
            // this would be configurable by the user. Unfortunately because of our
            // `CGShieldingWindowLevel() + 1` hack (see `set_fullscreen`), our window is
            // placed on top of the menu bar in exclusive fullscreen mode. This looks
            // broken so we always disable the menu bar in exclusive fullscreen. We may
            // still want to make this configurable for borderless fullscreen. Right now
            // we don't, for consistency. If we do, it should be documented that the
            // user-provided options are ignored in exclusive fullscreen.
            let mut options = proposed_options;
            let fullscreen = self.ivars().fullscreen.borrow();
            if let Some(Fullscreen::Exclusive(_)) = &*fullscreen {
                options = NSApplicationPresentationOptions::NSApplicationPresentationFullScreen
                    | NSApplicationPresentationOptions::NSApplicationPresentationHideDock
                    | NSApplicationPresentationOptions::NSApplicationPresentationHideMenuBar;
            }

            options
        }

        /// Invoked when entered fullscreen
        #[method(windowDidEnterFullScreen:)]
        fn window_did_enter_fullscreen(&self, _: Option<&AnyObject>) {
            trace_scope!("windowDidEnterFullScreen:");
            self.finish_fullscreen_toggle();
            self.ivars().initial_fullscreen.set(false);
            self.ivars().in_fullscreen_transition.set(false);
            if let Some(target_fullscreen) = self.ivars().target_fullscreen.take() {
                self.set_fullscreen(target_fullscreen);
            }
        }

        /// Invoked when exited fullscreen
        #[method(windowDidExitFullScreen:)]
        fn window_did_exit_fullscreen(&self, _: Option<&AnyObject>) {
            trace_scope!("windowDidExitFullScreen:");

            self.finish_fullscreen_toggle();
            self.restore_state_from_fullscreen();
            self.ivars().in_fullscreen_transition.set(false);
            if let Some(target_fullscreen) = self.ivars().target_fullscreen.take() {
                self.set_fullscreen(target_fullscreen);
            }
        }

        /// Invoked when fail to enter fullscreen
        ///
        /// When this window launch from a fullscreen app (e.g. launch from VS Code
        /// terminal), it creates a new virtual desktop and a transition animation.
        /// This animation takes one second and cannot be disable without
        /// elevated privileges. In this animation time, all toggleFullscreen events
        /// will be failed. In this implementation, we will try again after half a second
        /// (`winitRetryInitialFullscreen:`) until the window enters fullscreen, a retry fails
        /// while another change waits, a retry's transition doesn't start in time, or a change
        /// asked for in the meantime replaces it.
        /// It should be fine as we only do this at initialization (i.e with_fullscreen
        /// was set). A change asked for in the meantime waits for the retry and replaces it.
        ///
        /// From Apple doc:
        /// In some cases, the transition to enter full-screen mode can fail,
        /// due to being in the midst of handling some other animation or user gesture.
        /// This method indicates that there was an error, and you should clean up any
        /// work you may have done to prepare to enter full-screen mode.
        #[method(windowDidFailToEnterFullScreen:)]
        fn window_did_fail_to_enter_fullscreen(&self, _: Option<&AnyObject>) {
            trace_scope!("windowDidFailToEnterFullScreen:");
            let toggle = self.finish_fullscreen_toggle();
            self.ivars().in_fullscreen_transition.set(false);
            let presentation_options = toggle.and_then(|toggle| toggle.presentation_options);
            let change_waits = self.ivars().target_fullscreen.borrow().is_some();
            match after_failed_enter(self.ivars().initial_fullscreen.get(), change_waits) {
                AfterFailedEnter::Retry => {
                    // The display and presentation options stay as they are for the retry.
                    let retry =
                        FullscreenToggle { previous: None, presentation_options, started: false };
                    let retry_selector = sel!(winitRetryInitialFullscreen:);
                    self.ivars().fullscreen_toggle.send(
                        retry,
                        || unsafe {
                            self.performSelector_withObject_afterDelay(retry_selector, None, 0.5)
                        },
                        || (),
                    );
                },
                AfterFailedEnter::Abandon => self.abandon_fullscreen_enter(presentation_options),
            }
        }

        /// Invoked when the transition out of fullscreen fails. The window stays fullscreen.
        #[method(windowDidFailToExitFullScreen:)]
        fn window_did_fail_to_exit_fullscreen(&self, _: Option<&AnyObject>) {
            trace_scope!("windowDidFailToExitFullScreen:");
            let toggle = self.finish_fullscreen_toggle();
            self.ivars().in_fullscreen_transition.set(false);
            if self.ivars().fullscreen.borrow().is_none() {
                self.keep_fullscreen_after_failed_exit(toggle.and_then(|toggle| toggle.previous));
            }
            if let Some(target_fullscreen) = self.ivars().target_fullscreen.take() {
                self.set_fullscreen(target_fullscreen);
            }
        }

        // Invoked when the occlusion state of the window changes
        #[method(windowDidChangeOcclusionState:)]
        fn window_did_change_occlusion_state(&self, _: Option<&AnyObject>) {
            trace_scope!("windowDidChangeOcclusionState:");
            let visible = self.window().occlusionState().contains(NSWindowOcclusionState::Visible);
            self.queue_event(WindowEvent::Occluded(!visible));
        }

        #[method(windowDidChangeScreen:)]
        fn window_did_change_screen(&self, _: Option<&AnyObject>) {
            trace_scope!("windowDidChangeScreen:");
            let is_simple_fullscreen = self.ivars().is_simple_fullscreen.get();
            if is_simple_fullscreen {
                if let Some(screen) = self.window().screen() {
                    self.window().setFrame_display(screen.frame(), true);
                }
            }
        }
    }

    unsafe impl NSDraggingDestination for WindowDelegate {
        /// Invoked when the dragged image enters destination bounds or frame
        #[method(draggingEntered:)]
        fn dragging_entered(&self, sender: &NSObject) -> bool {
            trace_scope!("draggingEntered:");

            use std::path::PathBuf;

            let pb: Retained<NSPasteboard> = unsafe { msg_send_id![sender, draggingPasteboard] };
            let filenames = match pb.propertyListForType(unsafe { NSFilenamesPboardType }) {
                Some(filenames) => filenames,
                None => return false.into(),
            };
            let filenames: Retained<NSArray<NSString>> = unsafe { Retained::cast(filenames) };

            filenames.into_iter().for_each(|file| {
                let path = PathBuf::from(file.to_string());
                self.queue_event(WindowEvent::HoveredFile(path));
            });

            true
        }

        /// Invoked when the image is released
        #[method(prepareForDragOperation:)]
        fn prepare_for_drag_operation(&self, _sender: &NSObject) -> bool {
            trace_scope!("prepareForDragOperation:");
            true
        }

        /// Invoked after the released image has been removed from the screen
        #[method(performDragOperation:)]
        fn perform_drag_operation(&self, sender: &NSObject) -> bool {
            trace_scope!("performDragOperation:");

            use std::path::PathBuf;

            let pb: Retained<NSPasteboard> = unsafe { msg_send_id![sender, draggingPasteboard] };
            let filenames = match pb.propertyListForType(unsafe { NSFilenamesPboardType }) {
                Some(filenames) => filenames,
                None => return false.into(),
            };
            let filenames: Retained<NSArray<NSString>> = unsafe { Retained::cast(filenames) };

            filenames.into_iter().for_each(|file| {
                let path = PathBuf::from(file.to_string());
                self.queue_event(WindowEvent::DroppedFile(path));
            });

            true
        }

        /// Invoked when the dragging operation is complete
        #[method(concludeDragOperation:)]
        fn conclude_drag_operation(&self, _sender: Option<&NSObject>) {
            trace_scope!("concludeDragOperation:");
        }

        /// Invoked when the dragging operation is cancelled
        #[method(draggingExited:)]
        fn dragging_exited(&self, _sender: Option<&NSObject>) {
            trace_scope!("draggingExited:");
            self.queue_event(WindowEvent::HoveredFileCancelled);
        }
    }

    // Key-Value Observing
    unsafe impl WindowDelegate {
        /// Sent a while after a `toggleFullScreen:` from `set_fullscreen`, in case AppKit never
        /// starts or fails the transition it asked for. When the window didn't make the
        /// transition, the change `set_fullscreen` made for it is undone, so that `fullscreen`
        /// matches the window again. Then the change waiting in `target_fullscreen` is made, so
        /// it isn't held back for good.
        #[method(winitFullscreenToggleTimedOut:)]
        fn fullscreen_toggle_timed_out(&self, _: Option<&AnyObject>) {
            trace_scope!("winitFullscreenToggleTimedOut:");
            let Some(toggle) = self.ivars().fullscreen_toggle.time_out() else {
                return;
            };
            if self.ivars().in_fullscreen_transition.get() {
                return;
            }
            let window_is_fullscreen =
                self.window().styleMask().contains(NSWindowStyleMask::FullScreen);
            let fullscreen = self.ivars().fullscreen.borrow().clone();
            match unstarted_toggle(fullscreen.as_ref(), toggle.previous, window_is_fullscreen) {
                UnstartedToggle::Entered => self.ivars().initial_fullscreen.set(false),
                UnstartedToggle::Exited => self.restore_state_from_fullscreen(),
                UnstartedToggle::EnterIgnored => {
                    self.undo_fullscreen_enter(toggle.presentation_options);
                    // Restore style and zoom, including a maximize requested during the wait.
                    self.restore_state_from_fullscreen();
                    self.ivars().initial_fullscreen.set(false);
                },
                UnstartedToggle::ExitIgnored(previous) => {
                    self.keep_fullscreen_after_failed_exit(previous);
                },
            }
            if let Some(target_fullscreen) = self.ivars().target_fullscreen.take() {
                self.set_fullscreen(target_fullscreen);
            }
        }

        /// Sent half a second after the initial fullscreen transition failed: sends the toggle
        /// again, unless a change asked for in the meantime replaces it.
        #[method(winitRetryInitialFullscreen:)]
        fn retry_initial_fullscreen(&self, _: Option<&AnyObject>) {
            trace_scope!("winitRetryInitialFullscreen:");
            let Some(toggle) = self.ivars().fullscreen_toggle.time_out() else {
                return;
            };
            let change_waits = self.ivars().target_fullscreen.borrow().is_some();
            match after_failed_enter(self.ivars().initial_fullscreen.get(), change_waits) {
                AfterFailedEnter::Retry => self.send_fullscreen_toggle(self.window(), toggle),
                AfterFailedEnter::Abandon => {
                    self.abandon_fullscreen_enter(toggle.presentation_options)
                },
            }
        }

        #[method(observeValueForKeyPath:ofObject:change:context:)]
        fn observe_value(
            &self,
            key_path: Option<&NSString>,
            _object: Option<&AnyObject>,
            change: Option<&NSDictionary<NSKeyValueChangeKey, AnyObject>>,
            _context: *mut c_void,
        ) {
            trace_scope!("observeValueForKeyPath:ofObject:change:context:");
            // NOTE: We don't _really_ need to check the key path, as there should only be one, but
            // in the future we might want to observe other key paths.
            if key_path == Some(ns_string!("effectiveAppearance")) {
                let change = change.expect("requested a change dictionary in `addObserver`, but none was provided");
                let old = change.get(unsafe { NSKeyValueChangeOldKey }).expect("requested change dictionary did not contain `NSKeyValueChangeOldKey`");
                let new = change.get(unsafe { NSKeyValueChangeNewKey }).expect("requested change dictionary did not contain `NSKeyValueChangeNewKey`");

                // SAFETY: The value of `effectiveAppearance` is `NSAppearance`
                let old: *const AnyObject = old;
                let old: *const NSAppearance = old.cast();
                let old: &NSAppearance = unsafe { &*old };
                let new: *const AnyObject = new;
                let new: *const NSAppearance = new.cast();
                let new: &NSAppearance = unsafe { &*new };

                trace!(old = %unsafe { old.name() }, new = %unsafe { new.name() }, "effectiveAppearance changed");

                // Ignore the change if the window's theme is customized by the user (since in that
                // case the `effectiveAppearance` is only emitted upon said customization, and then
                // it's triggered directly by a user action, and we don't want to emit the event).
                if unsafe { self.window().appearance() }.is_some() {
                    return;
                }

                let old = appearance_to_theme(old);
                let new = appearance_to_theme(new);
                // Check that the theme changed in Winit's terms (the theme might have changed on
                // other parameters, such as level of contrast, but the event should not be emitted
                // in those cases).
                if old == new {
                    return;
                }

                self.queue_event(WindowEvent::ThemeChanged(new));
            } else {
                panic!("unknown observed keypath {key_path:?}");
            }
        }
    }
);

impl Drop for WindowDelegate {
    fn drop(&mut self) {
        unsafe {
            self.window().removeObserver_forKeyPath(self, ns_string!("effectiveAppearance"));
        }
    }
}

fn new_window(
    app_delegate: &ApplicationDelegate,
    attrs: &WindowAttributes,
    mtm: MainThreadMarker,
) -> Option<Retained<WinitWindow>> {
    autoreleasepool(|_| {
        let screen = match attrs.fullscreen.clone().map(Into::into) {
            Some(Fullscreen::Borderless(Some(monitor)))
            | Some(Fullscreen::Exclusive(VideoModeHandle { monitor, .. })) => {
                monitor.ns_screen(mtm).or_else(|| NSScreen::mainScreen(mtm))
            },
            Some(Fullscreen::Borderless(None)) => NSScreen::mainScreen(mtm),
            None => None,
        };
        let frame = match &screen {
            Some(screen) => screen.frame(),
            None => {
                let scale_factor = NSScreen::mainScreen(mtm)
                    .map(|screen| screen.backingScaleFactor() as f64)
                    .unwrap_or(1.0);
                let size = match attrs.inner_size {
                    Some(size) => {
                        let size = size.to_logical(scale_factor);
                        NSSize::new(size.width, size.height)
                    },
                    None => NSSize::new(800.0, 600.0),
                };
                let position = match attrs.position {
                    Some(position) => {
                        let position = position.to_logical(scale_factor);
                        flip_window_screen_coordinates(NSRect::new(
                            NSPoint::new(position.x, position.y),
                            size,
                        ))
                    },
                    // This value is ignored by calling win.center() below
                    None => NSPoint::new(0.0, 0.0),
                };
                NSRect::new(position, size)
            },
        };

        let mut masks = if (!attrs.decorations && screen.is_none())
            || attrs.platform_specific.titlebar_hidden
        {
            // Resizable without a titlebar or borders
            // if decorations is set to false, ignore pl_attrs
            //
            // if the titlebar is hidden, ignore other pl_attrs
            NSWindowStyleMask::Borderless
                | NSWindowStyleMask::Resizable
                | NSWindowStyleMask::Miniaturizable
        } else {
            // default case, resizable window with titlebar and titlebar buttons
            NSWindowStyleMask::Closable
                | NSWindowStyleMask::Miniaturizable
                | NSWindowStyleMask::Resizable
                | NSWindowStyleMask::Titled
        };

        if !attrs.resizable {
            masks &= !NSWindowStyleMask::Resizable;
        }

        if !attrs.enabled_buttons.contains(WindowButtons::MINIMIZE) {
            masks &= !NSWindowStyleMask::Miniaturizable;
        }

        if !attrs.enabled_buttons.contains(WindowButtons::CLOSE) {
            masks &= !NSWindowStyleMask::Closable;
        }

        if attrs.platform_specific.fullsize_content_view {
            masks |= NSWindowStyleMask::FullSizeContentView;
        }

        let window: Option<Retained<WinitWindow>> = unsafe {
            msg_send_id![
                super(mtm.alloc().set_ivars(())),
                initWithContentRect: frame,
                styleMask: masks,
                backing: NSBackingStoreType::NSBackingStoreBuffered,
                defer: false,
            ]
        };
        let window = window?;

        // It is very important for correct memory management that we
        // disable the extra release that would otherwise happen when
        // calling `close` on the window.
        unsafe { window.setReleasedWhenClosed(false) };

        window.setTitle(&NSString::from_str(&attrs.title));
        window.setAcceptsMouseMovedEvents(true);

        if let Some(identifier) = &attrs.platform_specific.tabbing_identifier {
            window.setTabbingIdentifier(&NSString::from_str(identifier));
            window.setTabbingMode(NSWindowTabbingMode::Preferred);
        }

        if attrs.content_protected {
            window.setSharingType(NSWindowSharingType::NSWindowSharingNone);
        }

        if attrs.platform_specific.titlebar_transparent {
            window.setTitlebarAppearsTransparent(true);
        }
        if attrs.platform_specific.title_hidden {
            window.setTitleVisibility(NSWindowTitleVisibility::NSWindowTitleHidden);
        }
        if attrs.platform_specific.titlebar_buttons_hidden {
            for titlebar_button in &[
                #[allow(deprecated)]
                NSWindowFullScreenButton,
                NSWindowButton::NSWindowMiniaturizeButton,
                NSWindowButton::NSWindowCloseButton,
                NSWindowButton::NSWindowZoomButton,
            ] {
                if let Some(button) = window.standardWindowButton(*titlebar_button) {
                    button.setHidden(true);
                }
            }
        }
        if attrs.platform_specific.movable_by_window_background {
            window.setMovableByWindowBackground(true);
        }

        if !attrs.enabled_buttons.contains(WindowButtons::MAXIMIZE) {
            if let Some(button) = window.standardWindowButton(NSWindowButton::NSWindowZoomButton) {
                button.setEnabled(false);
            }
        }

        if !attrs.platform_specific.has_shadow {
            window.setHasShadow(false);
        }
        if attrs.position.is_none() {
            window.center();
        }

        let view = WinitView::new(
            app_delegate,
            &window,
            attrs.platform_specific.accepts_first_mouse,
            attrs.platform_specific.movable_by_window_background,
            attrs.platform_specific.option_as_alt,
        );

        // The default value of `setWantsBestResolutionOpenGLSurface:` was `false` until
        // macos 10.14 and `true` after 10.15, we should set it to `YES` or `NO` to avoid
        // always the default system value in favour of the user's code
        #[allow(deprecated)]
        view.setWantsBestResolutionOpenGLSurface(!attrs.platform_specific.disallow_hidpi);

        // On Mojave, views automatically become layer-backed shortly after being added to
        // a window. Changing the layer-backedness of a view breaks the association between
        // the view and its associated OpenGL context. To work around this, on Mojave we
        // explicitly make the view layer-backed up front so that AppKit doesn't do it
        // itself and break the association with its context.
        if unsafe { NSAppKitVersionNumber }.floor() > NSAppKitVersionNumber10_12 {
            view.setWantsLayer(true);
        }

        // Configure the new view as the "key view" for the window
        window.setContentView(Some(&view));
        window.setInitialFirstResponder(Some(&view));

        if attrs.transparent {
            window.setOpaque(false);
            // See `set_transparent` for details on why we do this.
            window.setBackgroundColor(unsafe { Some(&NSColor::clearColor()) });
        }

        // register for drag and drop operations.
        window
            .registerForDraggedTypes(&NSArray::from_id_slice(&[
                unsafe { NSFilenamesPboardType }.copy()
            ]));

        Some(window)
    })
}

impl WindowDelegate {
    pub(super) fn new(
        app_delegate: &ApplicationDelegate,
        attrs: WindowAttributes,
        mtm: MainThreadMarker,
    ) -> Result<Retained<Self>, RootOsError> {
        let window = new_window(app_delegate, &attrs, mtm)
            .ok_or_else(|| os_error!(OsError::CreationError("couldn't create `NSWindow`")))?;

        #[cfg(feature = "rwh_06")]
        match attrs.parent_window.map(|handle| handle.0) {
            Some(rwh_06::RawWindowHandle::AppKit(handle)) => {
                // SAFETY: Caller ensures the pointer is valid or NULL
                // Unwrap is fine, since the pointer comes from `NonNull`.
                let parent_view: Retained<NSView> =
                    unsafe { Retained::retain(handle.ns_view.as_ptr().cast()) }.unwrap();
                let parent = parent_view.window().ok_or_else(|| {
                    os_error!(OsError::CreationError("parent view should be installed in a window"))
                })?;

                // SAFETY: We know that there are no parent -> child -> parent cycles since the only
                // place in `winit` where we allow making a window a child window is
                // right here, just after it's been created.
                unsafe {
                    parent.addChildWindow_ordered(&window, NSWindowOrderingMode::NSWindowAbove)
                };
            },
            Some(raw) => panic!("invalid raw window handle {raw:?} on macOS"),
            None => (),
        }

        let resize_increments =
            match attrs.resize_increments.map(|i| i.to_logical(window.backingScaleFactor() as _)) {
                Some(LogicalSize { width, height }) if width >= 1. && height >= 1. => {
                    NSSize::new(width, height)
                },
                _ => NSSize::new(1., 1.),
            };

        let scale_factor = window.backingScaleFactor() as _;

        if let Some(appearance) = theme_to_appearance(attrs.preferred_theme) {
            unsafe { window.setAppearance(Some(&appearance)) };
        }

        let delegate = mtm.alloc().set_ivars(State {
            app_delegate: app_delegate.retain(),
            window: window.retain(),
            previous_position: Cell::new(flip_window_screen_coordinates(window.frame())),
            previous_scale_factor: Cell::new(scale_factor),
            resize_increments: Cell::new(resize_increments),
            decorations: Cell::new(attrs.decorations),
            resizable: Cell::new(attrs.resizable),
            maximized: Cell::new(attrs.maximized),
            save_presentation_opts: Cell::new(None),
            initial_fullscreen: Cell::new(attrs.fullscreen.is_some()),
            fullscreen: RefCell::new(None),
            target_fullscreen: RefCell::new(None),
            in_fullscreen_transition: Cell::new(false),
            fullscreen_toggle: FullscreenToggleState::default(),
            standard_frame: Cell::new(None),
            is_simple_fullscreen: Cell::new(false),
            saved_style: Cell::new(None),
            is_borderless_game: Cell::new(attrs.platform_specific.borderless_game),
        });
        let delegate: Retained<WindowDelegate> = unsafe { msg_send_id![super(delegate), init] };

        if scale_factor != 1.0 {
            let delegate = delegate.clone();
            RunLoop::main(mtm).queue_closure(move || {
                delegate.handle_scale_factor_changed(scale_factor);
            });
        }
        window.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));

        // Listen for theme change event.
        //
        // SAFETY: The observer is un-registered in the `Drop` of the delegate.
        unsafe {
            window.addObserver_forKeyPath_options_context(
                &delegate,
                ns_string!("effectiveAppearance"),
                NSKeyValueObservingOptions::NSKeyValueObservingOptionNew
                    | NSKeyValueObservingOptions::NSKeyValueObservingOptionOld,
                ptr::null_mut(),
            )
        };

        if attrs.blur {
            delegate.set_blur(attrs.blur);
        }

        if let Some(dim) = attrs.min_inner_size {
            delegate.set_min_inner_size(Some(dim));
        }
        if let Some(dim) = attrs.max_inner_size {
            delegate.set_max_inner_size(Some(dim));
        }

        delegate.set_window_level(attrs.window_level);

        delegate.set_cursor(attrs.cursor);

        // XXX Send `Focused(false)` right after creating the window delegate, so we won't
        // obscure the real focused events on the startup.
        delegate.queue_event(WindowEvent::Focused(false));

        // Set fullscreen mode after we setup everything
        delegate.set_fullscreen(attrs.fullscreen.map(Into::into));
        let initial_fullscreen = initial_fullscreen_sent(
            delegate.ivars().initial_fullscreen.get(),
            &delegate.ivars().fullscreen_toggle,
        );
        delegate.ivars().initial_fullscreen.set(initial_fullscreen);

        // Setting the window as key has to happen *after* we set the fullscreen
        // state, since otherwise we'll briefly see the window at normal size
        // before it transitions.
        if attrs.visible {
            if attrs.active {
                // Tightly linked with `app_state::window_activation_hack`
                window.makeKeyAndOrderFront(None);
            } else {
                window.orderFront(None);
            }
        }

        if attrs.maximized {
            delegate.set_maximized(attrs.maximized);
        }

        Ok(delegate)
    }

    #[track_caller]
    pub(super) fn view(&self) -> Retained<WinitView> {
        // SAFETY: The view inside WinitWindow is always `WinitView`
        unsafe { Retained::cast(self.window().contentView().unwrap()) }
    }

    #[track_caller]
    pub(super) fn window(&self) -> &WinitWindow {
        &self.ivars().window
    }

    #[track_caller]
    pub(crate) fn id(&self) -> WindowId {
        self.window().id()
    }

    pub(crate) fn queue_event(&self, event: WindowEvent) {
        self.ivars().app_delegate.maybe_queue_window_event(self.window().id(), event);
    }

    fn handle_scale_factor_changed(&self, scale_factor: CGFloat) {
        let app_delegate = &self.ivars().app_delegate;
        let window = self.window();

        let content_size = window.contentRectForFrameRect(window.frame()).size;
        let content_size = LogicalSize::new(content_size.width, content_size.height);

        let suggested_size = content_size.to_physical(scale_factor);
        let new_inner_size = Arc::new(Mutex::new(suggested_size));
        app_delegate.handle_window_event(window.id(), WindowEvent::ScaleFactorChanged {
            scale_factor,
            inner_size_writer: InnerSizeWriter::new(Arc::downgrade(&new_inner_size)),
        });
        let physical_size = *new_inner_size.lock().unwrap();
        drop(new_inner_size);

        if physical_size != suggested_size {
            let logical_size = physical_size.to_logical(scale_factor);
            let size = NSSize::new(logical_size.width, logical_size.height);
            window.setContentSize(size);
        }
        app_delegate.handle_window_event(window.id(), WindowEvent::Resized(physical_size));
    }

    fn emit_move_event(&self) {
        let position = flip_window_screen_coordinates(self.window().frame());
        if self.ivars().previous_position.get() == position {
            return;
        }
        self.ivars().previous_position.set(position);

        let position =
            LogicalPosition::new(position.x, position.y).to_physical(self.scale_factor());
        self.queue_event(WindowEvent::Moved(position));
    }

    fn set_style_mask(&self, mask: NSWindowStyleMask) {
        self.window().setStyleMask(mask);
        // If we don't do this, key handling will break
        // (at least until the window is clicked again/etc.)
        let _ = self.window().makeFirstResponder(Some(&self.view()));
    }

    pub fn set_title(&self, title: &str) {
        self.window().setTitle(&NSString::from_str(title))
    }

    pub fn set_transparent(&self, transparent: bool) {
        // This is just a hint for Quartz, it doesn't actually speculate with window alpha.
        // Providing a wrong value here could result in visual artifacts, when the window is
        // transparent.
        self.window().setOpaque(!transparent);

        // AppKit draws the window with a background color by default, which is usually really
        // nice, but gets in the way when we want to allow the contents of the window to be
        // transparent, as in that case, the transparent contents will just be drawn on top of
        // the background color. As such, to allow the window to be transparent, we must also set
        // the background color to one with an empty alpha channel.
        let color = if transparent {
            unsafe { NSColor::clearColor() }
        } else {
            unsafe { NSColor::windowBackgroundColor() }
        };

        self.window().setBackgroundColor(Some(&color));
    }

    pub fn set_blur(&self, blur: bool) {
        // NOTE: in general we want to specify the blur radius, but the choice of 80
        // should be a reasonable default.
        let radius = if blur { 80 } else { 0 };
        let window_number = unsafe { self.window().windowNumber() };
        unsafe {
            ffi::CGSSetWindowBackgroundBlurRadius(
                ffi::CGSMainConnectionID(),
                window_number,
                radius,
            );
        }
    }

    pub fn set_visible(&self, visible: bool) {
        match visible {
            true => self.window().makeKeyAndOrderFront(None),
            false => self.window().orderOut(None),
        }
    }

    #[inline]
    pub fn is_visible(&self) -> Option<bool> {
        Some(self.window().isVisible())
    }

    pub fn request_redraw(&self) {
        self.ivars().app_delegate.queue_redraw(self.window().id());
    }

    #[inline]
    pub fn pre_present_notify(&self) {}

    pub fn outer_position(&self) -> Result<PhysicalPosition<i32>, NotSupportedError> {
        let position = flip_window_screen_coordinates(self.window().frame());
        Ok(LogicalPosition::new(position.x, position.y).to_physical(self.scale_factor()))
    }

    pub fn inner_position(&self) -> Result<PhysicalPosition<i32>, NotSupportedError> {
        let content_rect = self.window().contentRectForFrameRect(self.window().frame());
        let position = flip_window_screen_coordinates(content_rect);
        Ok(LogicalPosition::new(position.x, position.y).to_physical(self.scale_factor()))
    }

    pub fn set_outer_position(&self, position: Position) {
        let position = position.to_logical(self.scale_factor());
        let point = flip_window_screen_coordinates(NSRect::new(
            NSPoint::new(position.x, position.y),
            self.window().frame().size,
        ));
        unsafe { self.window().setFrameOrigin(point) };
    }

    #[inline]
    pub fn inner_size(&self) -> PhysicalSize<u32> {
        let content_rect = self.window().contentRectForFrameRect(self.window().frame());
        let logical = LogicalSize::new(content_rect.size.width, content_rect.size.height);
        logical.to_physical(self.scale_factor())
    }

    #[inline]
    pub fn outer_size(&self) -> PhysicalSize<u32> {
        let frame = self.window().frame();
        let logical = LogicalSize::new(frame.size.width, frame.size.height);
        logical.to_physical(self.scale_factor())
    }

    #[inline]
    pub fn request_inner_size(&self, size: Size) -> Option<PhysicalSize<u32>> {
        let scale_factor = self.scale_factor();
        let size = size.to_logical(scale_factor);
        self.window().setContentSize(NSSize::new(size.width, size.height));
        None
    }

    pub fn set_min_inner_size(&self, dimensions: Option<Size>) {
        let dimensions =
            dimensions.unwrap_or(Size::Logical(LogicalSize { width: 0.0, height: 0.0 }));
        let min_size = dimensions.to_logical::<CGFloat>(self.scale_factor());

        let min_size = NSSize::new(min_size.width, min_size.height);
        unsafe { self.window().setContentMinSize(min_size) };

        // If necessary, resize the window to match constraint
        let mut current_size = self.window().contentRectForFrameRect(self.window().frame()).size;
        if current_size.width < min_size.width {
            current_size.width = min_size.width;
        }
        if current_size.height < min_size.height {
            current_size.height = min_size.height;
        }
        self.window().setContentSize(current_size);
    }

    pub fn set_max_inner_size(&self, dimensions: Option<Size>) {
        let dimensions = dimensions.unwrap_or(Size::Logical(LogicalSize {
            width: f32::MAX as f64,
            height: f32::MAX as f64,
        }));
        let scale_factor = self.scale_factor();
        let max_size = dimensions.to_logical::<CGFloat>(scale_factor);

        let max_size = NSSize::new(max_size.width, max_size.height);
        unsafe { self.window().setContentMaxSize(max_size) };

        // If necessary, resize the window to match constraint
        let mut current_size = self.window().contentRectForFrameRect(self.window().frame()).size;
        if max_size.width < current_size.width {
            current_size.width = max_size.width;
        }
        if max_size.height < current_size.height {
            current_size.height = max_size.height;
        }
        self.window().setContentSize(current_size);
    }

    pub fn resize_increments(&self) -> Option<PhysicalSize<u32>> {
        let increments = self.ivars().resize_increments.get();
        let (w, h) = (increments.width, increments.height);
        if w > 1.0 || h > 1.0 {
            Some(LogicalSize::new(w, h).to_physical(self.scale_factor()))
        } else {
            None
        }
    }

    pub fn set_resize_increments(&self, increments: Option<Size>) {
        // XXX the resize increments are only used during live resizes.
        self.ivars().resize_increments.set(
            increments
                .map(|increments| {
                    let logical = increments.to_logical::<f64>(self.scale_factor());
                    NSSize::new(logical.width.max(1.0), logical.height.max(1.0))
                })
                .unwrap_or_else(|| NSSize::new(1.0, 1.0)),
        );
    }

    pub(crate) fn set_resize_increments_inner(&self, size: NSSize) {
        // It was concluded (#2411) that there is never a use-case for
        // "outer" resize increments, hence we set "inner" ones here.
        // ("outer" in macOS being just resizeIncrements, and "inner" - contentResizeIncrements)
        // This is consistent with X11 size hints behavior
        self.window().setContentResizeIncrements(size);
    }

    #[inline]
    pub fn set_resizable(&self, resizable: bool) {
        self.ivars().resizable.set(resizable);
        let fullscreen = self.ivars().fullscreen.borrow().is_some();
        if !fullscreen {
            let mut mask = self.window().styleMask();
            if resizable {
                mask |= NSWindowStyleMask::Resizable;
            } else {
                mask &= !NSWindowStyleMask::Resizable;
            }
            self.set_style_mask(mask);
        }
        // Otherwise, we don't change the mask until we exit fullscreen.
    }

    #[inline]
    pub fn is_resizable(&self) -> bool {
        self.window().isResizable()
    }

    #[inline]
    pub fn set_enabled_buttons(&self, buttons: WindowButtons) {
        let mut mask = self.window().styleMask();

        if buttons.contains(WindowButtons::CLOSE) {
            mask |= NSWindowStyleMask::Closable;
        } else {
            mask &= !NSWindowStyleMask::Closable;
        }

        if buttons.contains(WindowButtons::MINIMIZE) {
            mask |= NSWindowStyleMask::Miniaturizable;
        } else {
            mask &= !NSWindowStyleMask::Miniaturizable;
        }

        // This must happen before the button's "enabled" status has been set,
        // hence we do it synchronously.
        self.set_style_mask(mask);

        // We edit the button directly instead of using `NSResizableWindowMask`,
        // since that mask also affect the resizability of the window (which is
        // controllable by other means in `winit`).
        if let Some(button) = self.window().standardWindowButton(NSWindowButton::NSWindowZoomButton)
        {
            button.setEnabled(buttons.contains(WindowButtons::MAXIMIZE));
        }
    }

    #[inline]
    pub fn enabled_buttons(&self) -> WindowButtons {
        let mut buttons = WindowButtons::empty();
        if self.window().isMiniaturizable() {
            buttons |= WindowButtons::MINIMIZE;
        }
        if self
            .window()
            .standardWindowButton(NSWindowButton::NSWindowZoomButton)
            .map(|b| b.isEnabled())
            .unwrap_or(true)
        {
            buttons |= WindowButtons::MAXIMIZE;
        }
        if self.window().hasCloseBox() {
            buttons |= WindowButtons::CLOSE;
        }
        buttons
    }

    pub fn set_cursor(&self, cursor: Cursor) {
        let view = self.view();

        let cursor = match cursor {
            Cursor::Icon(icon) => cursor_from_icon(icon),
            Cursor::Custom(cursor) => cursor.inner.0,
        };

        if view.cursor_icon() == cursor {
            return;
        }

        view.set_cursor_icon(cursor);
        self.window().invalidateCursorRectsForView(&view);
    }

    #[inline]
    pub fn set_cursor_grab(&self, mode: CursorGrabMode) -> Result<(), ExternalError> {
        let associate_mouse_cursor = match mode {
            CursorGrabMode::Locked => false,
            CursorGrabMode::None => true,
            CursorGrabMode::Confined => {
                return Err(ExternalError::NotSupported(NotSupportedError::new()))
            },
        };

        // TODO: Do this for real https://stackoverflow.com/a/40922095/5435443
        CGDisplay::associate_mouse_and_mouse_cursor_position(associate_mouse_cursor)
            .map_err(|status| ExternalError::Os(os_error!(OsError::CGError(status))))
    }

    #[inline]
    pub fn set_cursor_visible(&self, visible: bool) {
        let view = self.view();
        let state_changed = view.set_cursor_visible(visible);
        if state_changed {
            self.window().invalidateCursorRectsForView(&view);
        }
    }

    #[inline]
    pub fn scale_factor(&self) -> f64 {
        self.window().backingScaleFactor() as _
    }

    #[inline]
    pub fn set_cursor_position(&self, cursor_position: Position) -> Result<(), ExternalError> {
        let physical_window_position = self.inner_position().unwrap();
        let scale_factor = self.scale_factor();
        let window_position = physical_window_position.to_logical::<CGFloat>(scale_factor);
        let logical_cursor_position = cursor_position.to_logical::<CGFloat>(scale_factor);
        let point = CGPoint {
            x: logical_cursor_position.x + window_position.x,
            y: logical_cursor_position.y + window_position.y,
        };
        CGDisplay::warp_mouse_cursor_position(point)
            .map_err(|e| ExternalError::Os(os_error!(OsError::CGError(e))))?;
        CGDisplay::associate_mouse_and_mouse_cursor_position(true)
            .map_err(|e| ExternalError::Os(os_error!(OsError::CGError(e))))?;

        Ok(())
    }

    #[inline]
    pub fn drag_window(&self) -> Result<(), ExternalError> {
        let mtm = MainThreadMarker::from(self);
        let event =
            NSApplication::sharedApplication(mtm).currentEvent().ok_or(ExternalError::Ignored)?;
        self.window().performWindowDragWithEvent(&event);
        Ok(())
    }

    #[inline]
    pub fn drag_resize_window(&self, _direction: ResizeDirection) -> Result<(), ExternalError> {
        Err(ExternalError::NotSupported(NotSupportedError::new()))
    }

    #[inline]
    pub fn show_window_menu(&self, _position: Position) {}

    #[inline]
    pub fn set_cursor_hittest(&self, hittest: bool) -> Result<(), ExternalError> {
        self.window().setIgnoresMouseEvents(!hittest);
        Ok(())
    }

    pub(crate) fn is_zoomed(&self) -> bool {
        // because `isZoomed` doesn't work if the window's borderless,
        // we make it resizable temporarily.
        let curr_mask = self.window().styleMask();

        let required = NSWindowStyleMask::Titled | NSWindowStyleMask::Resizable;
        let needs_temp_mask = !curr_mask.contains(required);
        if needs_temp_mask {
            self.set_style_mask(required);
        }

        let is_zoomed = self.window().isZoomed();

        // Roll back temp styles
        if needs_temp_mask {
            self.set_style_mask(curr_mask);
        }

        is_zoomed
    }

    fn saved_style(&self) -> NSWindowStyleMask {
        let base_mask =
            self.ivars().saved_style.take().unwrap_or_else(|| self.window().styleMask());
        if self.ivars().resizable.get() {
            base_mask | NSWindowStyleMask::Resizable
        } else {
            base_mask & !NSWindowStyleMask::Resizable
        }
    }

    /// Sends `toggleFullScreen:` for `set_fullscreen`. Later changes wait until the transition
    /// it asks for ends or fails, or until it doesn't start within a second. The toggle is
    /// recorded and
    /// its timeout scheduled before it is sent, so a transition notification that AppKit
    /// delivers before `toggleFullScreen:` returns still finds it.
    fn send_fullscreen_toggle(&self, window: &WinitWindow, toggle: FullscreenToggle) {
        self.cancel_fullscreen_toggle_timeout();
        let timed_out = sel!(winitFullscreenToggleTimedOut:);
        self.ivars().fullscreen_toggle.send(
            toggle,
            || unsafe { self.performSelector_withObject_afterDelay(timed_out, None, 1.0) },
            || window.toggleFullScreen(None),
        );
    }

    /// The transition the toggle from `send_fullscreen_toggle` asked for has started.
    fn fullscreen_toggle_started(&self) {
        if self.ivars().fullscreen_toggle.start() {
            self.cancel_fullscreen_toggle_timeout();
        }
    }

    /// The transition has ended or failed: removes the toggle from `send_fullscreen_toggle`, if
    /// one is recorded, and its timeout.
    fn finish_fullscreen_toggle(&self) -> Option<FullscreenToggle> {
        let toggle = self.ivars().fullscreen_toggle.finish();
        if toggle.is_some() {
            self.cancel_fullscreen_toggle_timeout();
        }
        toggle
    }

    /// Undoes what `set_fullscreen` did outside the window to enter fullscreen when the window
    /// didn't enter it: releases an exclusive display and puts back the presentation options it
    /// changed (`presentation_options`). The caller restores the window's own state.
    fn undo_fullscreen_enter(
        &self,
        presentation_options: Option<NSApplicationPresentationOptions>,
    ) {
        let fullscreen = self.ivars().fullscreen.borrow().clone();
        if let Some(Fullscreen::Exclusive(video_mode)) = fullscreen {
            restore_and_release_display(&video_mode.monitor());
            self.window().setLevel(ffi::kCGNormalWindowLevel as NSWindowLevel);
        }
        if let Some(presentation_options) = presentation_options {
            let mtm = MainThreadMarker::from(self);
            NSApplication::sharedApplication(mtm).setPresentationOptions(presentation_options);
        }
    }

    /// Abandons a failed fullscreen entry, a toggle whose transition didn't start, or a scheduled
    /// initial retry. Undoes the entry, restores the window's state, stops retrying, and makes the
    /// change waiting in `target_fullscreen`, if any.
    fn abandon_fullscreen_enter(
        &self,
        presentation_options: Option<NSApplicationPresentationOptions>,
    ) {
        self.undo_fullscreen_enter(presentation_options);
        self.restore_state_from_fullscreen();
        self.ivars().initial_fullscreen.set(false);
        if let Some(target_fullscreen) = self.ivars().target_fullscreen.take() {
            self.set_fullscreen(target_fullscreen);
        }
    }

    /// Records the fullscreen state the window stays in when a transition out of fullscreen
    /// didn't happen. `previous` is the state before `set_fullscreen` asked for the exit, or
    /// before an exit from exclusive fullscreen that it didn't ask for started. An exclusive
    /// display was released when the exit started, so a window that was in exclusive fullscreen
    /// is in borderless fullscreen now, with borderless presentation options.
    fn keep_fullscreen_after_failed_exit(&self, previous: Option<Fullscreen>) {
        let still = match fullscreen_after_failed_exit(previous) {
            FullscreenAfterFailedExit::KeepBorderless(monitor) => Fullscreen::Borderless(monitor),
            FullscreenAfterFailedExit::UseCurrentMonitor { restore_presentation_options } => {
                if restore_presentation_options {
                    let mtm = MainThreadMarker::from(self);
                    let app = NSApplication::sharedApplication(mtm);
                    self.restore_borderless_presentation_options(&app);
                }
                Fullscreen::Borderless(self.current_monitor_inner())
            },
        };
        self.ivars().fullscreen.replace(Some(still));
    }

    /// Puts back the presentation options saved before exclusive fullscreen, or the borderless
    /// fullscreen defaults.
    fn restore_borderless_presentation_options(&self, app: &NSApplication) {
        let presentation_options = self.ivars().save_presentation_opts.get().unwrap_or(
            NSApplicationPresentationOptions::NSApplicationPresentationFullScreen
                | NSApplicationPresentationOptions::NSApplicationPresentationAutoHideDock
                | NSApplicationPresentationOptions::NSApplicationPresentationAutoHideMenuBar,
        );
        app.setPresentationOptions(presentation_options);
    }

    fn cancel_fullscreen_toggle_timeout(&self) {
        let timed_out = sel!(winitFullscreenToggleTimedOut:);
        let retry = sel!(winitRetryInitialFullscreen:);
        unsafe {
            NSObject::cancelPreviousPerformRequestsWithTarget_selector_object(
                self, timed_out, None,
            );
            NSObject::cancelPreviousPerformRequestsWithTarget_selector_object(self, retry, None);
        };
    }

    /// This is called when the window has left fullscreen, whether by the
    /// user clicking on the green fullscreen button or programmatically by
    /// `toggleFullScreen:`, and when an enter that didn't happen is undone.
    /// It applies the recorded maximized state even while the transition
    /// that ended is still marked as running.
    pub(crate) fn restore_state_from_fullscreen(&self) {
        self.ivars().fullscreen.replace(None);

        let maximized = self.ivars().maximized.get();
        let mask = self.saved_style();

        self.set_style_mask(mask);
        self.apply_maximized(false, maximized);
    }

    #[inline]
    pub fn set_minimized(&self, minimized: bool) {
        let is_minimized = self.window().isMiniaturized();
        if is_minimized == minimized {
            return;
        }

        if minimized {
            self.window().miniaturize(Some(self));
        } else {
            unsafe { self.window().deminiaturize(Some(self)) };
        }
    }

    #[inline]
    pub fn is_minimized(&self) -> Option<bool> {
        Some(self.window().isMiniaturized())
    }

    #[inline]
    pub fn set_maximized(&self, maximized: bool) {
        let ivars = self.ivars();
        let pending = fullscreen_pending(
            ivars.fullscreen.borrow().is_some(),
            ivars.in_fullscreen_transition.get(),
            &ivars.fullscreen_toggle,
        );
        self.apply_maximized(pending, maximized);
    }

    /// Records `maximized` for `restore_state_from_fullscreen` while fullscreen is pending
    /// (`fullscreen_pending`), and zooms or unzooms the window otherwise.
    fn apply_maximized(&self, fullscreen_pending: bool, maximized: bool) {
        let mtm = MainThreadMarker::from(self);
        let mut is_zoomed = false;
        match maximize_action(fullscreen_pending, maximized, || {
            is_zoomed = self.is_zoomed();
            is_zoomed
        }) {
            MaximizeAction::Record => {
                // `restore_state_from_fullscreen` applies it.
                self.ivars().maximized.set(maximized);
                return;
            },
            MaximizeAction::Keep => return,
            MaximizeAction::Zoom => (),
        }

        // Save the standard frame sized if it is not zoomed
        if !is_zoomed {
            self.ivars().standard_frame.set(Some(self.window().frame()));
        }

        self.ivars().maximized.set(maximized);

        if self.window().styleMask().contains(NSWindowStyleMask::Resizable) {
            // Just use the native zoom if resizable
            self.window().zoom(None);
        } else {
            // if it's not resizable, we set the frame directly
            let new_rect = if maximized {
                let screen = NSScreen::mainScreen(mtm).expect("no screen found");
                screen.visibleFrame()
            } else {
                self.ivars().standard_frame.get().unwrap_or(DEFAULT_STANDARD_FRAME)
            };
            self.window().setFrame_display(new_rect, false);
        }
    }

    #[inline]
    pub(crate) fn fullscreen(&self) -> Option<Fullscreen> {
        self.ivars().fullscreen.borrow().clone()
    }

    #[inline]
    pub fn is_maximized(&self) -> bool {
        self.is_zoomed()
    }

    #[inline]
    pub(crate) fn set_fullscreen(&self, fullscreen: Option<Fullscreen>) {
        let mtm = MainThreadMarker::from(self);
        let app = NSApplication::sharedApplication(mtm);

        if self.ivars().is_simple_fullscreen.get() {
            return;
        }
        let ivars = self.ivars();
        if fullscreen_change_must_wait(
            ivars.in_fullscreen_transition.get(),
            &ivars.fullscreen_toggle,
        ) {
            // We can't set fullscreen here: AppKit drops a `toggleFullScreen:` sent before the
            // transition an earlier one asked for has ended.
            // Set fullscreen after transition.
            self.ivars().target_fullscreen.replace(Some(fullscreen));
            return;
        }
        let old_fullscreen = self.ivars().fullscreen.borrow().clone();
        if fullscreen == old_fullscreen {
            return;
        }

        // If the fullscreen is on a different monitor, we must move the window
        // to that monitor before we toggle fullscreen (as `toggleFullScreen`
        // does not take a screen parameter, but uses the current screen)
        if let Some(ref fullscreen) = fullscreen {
            let new_screen = match fullscreen {
                Fullscreen::Borderless(Some(monitor)) => monitor.clone(),
                Fullscreen::Borderless(None) => {
                    if let Some(monitor) = self.current_monitor_inner() {
                        monitor
                    } else {
                        return;
                    }
                },
                Fullscreen::Exclusive(video_mode) => video_mode.monitor(),
            }
            .ns_screen(mtm)
            .unwrap();

            let old_screen = self.window().screen().unwrap();
            if old_screen != new_screen {
                unsafe { self.window().setFrameOrigin(new_screen.frame().origin) };
            }
        }

        if let Some(Fullscreen::Exclusive(ref video_mode)) = fullscreen {
            // Note: `enterFullScreenMode:withOptions:` seems to do the exact
            // same thing as we're doing here (captures the display, sets the
            // video mode, and hides the menu bar and dock), with the exception
            // of that I couldn't figure out how to set the display mode with
            // it. I think `enterFullScreenMode:withOptions:` is still using the
            // older display mode API where display modes were of the type
            // `CFDictionary`, but this has changed, so we can't obtain the
            // correct parameter for this any longer. Apple's code samples for
            // this function seem to just pass in "YES" for the display mode
            // parameter, which is not consistent with the docs saying that it
            // takes a `NSDictionary`..

            let monitor = video_mode.monitor();
            let display_id = monitor.native_identifier();

            // Release the display of exclusive fullscreen on another monitor before this one is
            // captured, since restoring the display configuration also undoes this mode.
            let old_monitor = match &old_fullscreen {
                Some(Fullscreen::Exclusive(old_video_mode)) => Some(old_video_mode.monitor()),
                _ => None,
            };
            if let Some(old_monitor) = exclusive_monitor_to_release(old_monitor, &monitor) {
                restore_and_release_display(&old_monitor);
            }

            let mut fade_token = ffi::kCGDisplayFadeReservationInvalidToken;

            if matches!(old_fullscreen, Some(Fullscreen::Borderless(_))) {
                self.ivars().save_presentation_opts.replace(Some(app.presentationOptions()));
            }

            unsafe {
                // Fade to black (and wait for the fade to complete) to hide the
                // flicker from capturing the display and switching display mode
                if ffi::CGAcquireDisplayFadeReservation(5.0, &mut fade_token)
                    == ffi::kCGErrorSuccess
                {
                    ffi::CGDisplayFade(
                        fade_token,
                        0.3,
                        ffi::kCGDisplayBlendNormal,
                        ffi::kCGDisplayBlendSolidColor,
                        0.0,
                        0.0,
                        0.0,
                        ffi::TRUE,
                    );
                }

                assert_eq!(ffi::CGDisplayCapture(display_id), ffi::kCGErrorSuccess);
            }

            unsafe {
                let result = ffi::CGDisplaySetDisplayMode(
                    display_id,
                    video_mode.native_mode.0,
                    std::ptr::null(),
                );
                assert!(result == ffi::kCGErrorSuccess, "failed to set video mode");

                // After the display has been configured, fade back in
                // asynchronously
                if fade_token != ffi::kCGDisplayFadeReservationInvalidToken {
                    ffi::CGDisplayFade(
                        fade_token,
                        0.6,
                        ffi::kCGDisplayBlendSolidColor,
                        ffi::kCGDisplayBlendNormal,
                        0.0,
                        0.0,
                        0.0,
                        ffi::FALSE,
                    );
                    ffi::CGReleaseDisplayFadeReservation(fade_token);
                }
            }
        }

        self.ivars().fullscreen.replace(fullscreen.clone());

        let previous = old_fullscreen.clone();
        let toggle_fullscreen =
            |window: &WinitWindow,
             presentation_options: Option<NSApplicationPresentationOptions>| {
                // Window level must be restored from `CGShieldingWindowLevel()
                // + 1` back to normal in order for `toggleFullScreen` to do
                // anything
                window.setLevel(ffi::kCGNormalWindowLevel as NSWindowLevel);
                let toggle = FullscreenToggle { previous, presentation_options, started: false };
                self.send_fullscreen_toggle(window, toggle);
            };

        match (old_fullscreen, fullscreen) {
            (None, Some(fullscreen)) => {
                // Recorded before the toggle for the exit. `windowWillEnterFullScreen:` keeps it,
                // and `set_maximized` changes it while the enter waits or runs.
                self.ivars().maximized.set(self.is_zoomed());

                // `toggleFullScreen` doesn't work if the `StyleMask` is none, so we
                // set a normal style temporarily. The previous state will be
                // restored in `WindowDelegate::window_did_exit_fullscreen`.
                let curr_mask = self.window().styleMask();
                let required = NSWindowStyleMask::Titled | NSWindowStyleMask::Resizable;
                if !curr_mask.contains(required) {
                    self.set_style_mask(required);
                    self.ivars().saved_style.set(Some(curr_mask));
                }

                // In borderless games, we want to disable the dock and menu bar
                // by setting the presentation options. We do this here rather than in
                // `window:willUseFullScreenPresentationOptions` because for some reason
                // the menu bar remains interactable despite being hidden.
                let mut previous_presentation_options = None;
                if self.is_borderless_game() && matches!(fullscreen, Fullscreen::Borderless(_)) {
                    previous_presentation_options = Some(app.presentationOptions());
                    let presentation_options = NSApplicationPresentationOptions::NSApplicationPresentationHideDock
                            | NSApplicationPresentationOptions::NSApplicationPresentationHideMenuBar;
                    app.setPresentationOptions(presentation_options);
                }

                toggle_fullscreen(self.window(), previous_presentation_options);
            },
            (Some(Fullscreen::Borderless(_)), None) => {
                // State is restored by `window_did_exit_fullscreen`
                toggle_fullscreen(self.window(), None);
            },
            (Some(Fullscreen::Exclusive(ref video_mode)), None) => {
                restore_and_release_display(&video_mode.monitor());
                toggle_fullscreen(self.window(), None);
            },
            (Some(Fullscreen::Borderless(_)), Some(Fullscreen::Exclusive(_))) => {
                // If we're already in fullscreen mode, calling
                // `CGDisplayCapture` will place the shielding window on top of
                // our window, which results in a black display and is not what
                // we want. So, we must place our window on top of the shielding
                // window. Unfortunately, this also makes our window be on top
                // of the menu bar, and this looks broken, so we must make sure
                // that the menu bar is disabled. This is done in the window
                // delegate in `window:willUseFullScreenPresentationOptions:`.
                self.ivars().save_presentation_opts.set(Some(app.presentationOptions()));

                let presentation_options =
                    NSApplicationPresentationOptions::NSApplicationPresentationFullScreen
                        | NSApplicationPresentationOptions::NSApplicationPresentationHideDock
                        | NSApplicationPresentationOptions::NSApplicationPresentationHideMenuBar;
                app.setPresentationOptions(presentation_options);

                let window_level = unsafe { ffi::CGShieldingWindowLevel() } as NSWindowLevel + 1;
                self.window().setLevel(window_level);
            },
            (Some(Fullscreen::Exclusive(ref video_mode)), Some(Fullscreen::Borderless(_))) => {
                self.restore_borderless_presentation_options(&app);

                restore_and_release_display(&video_mode.monitor());

                // Restore the normal window level following the Borderless fullscreen
                // `CGShieldingWindowLevel() + 1` hack.
                self.window().setLevel(ffi::kCGNormalWindowLevel as NSWindowLevel);
            },
            _ => {},
        };
    }

    #[inline]
    pub fn set_decorations(&self, decorations: bool) {
        if decorations == self.ivars().decorations.get() {
            return;
        }

        self.ivars().decorations.set(decorations);

        let fullscreen = self.ivars().fullscreen.borrow().is_some();
        let resizable = self.ivars().resizable.get();

        // If we're in fullscreen mode, we wait to apply decoration changes
        // until we're in `window_did_exit_fullscreen`.
        if fullscreen {
            return;
        }

        let new_mask = {
            let mut new_mask = if decorations {
                NSWindowStyleMask::Closable
                    | NSWindowStyleMask::Miniaturizable
                    | NSWindowStyleMask::Resizable
                    | NSWindowStyleMask::Titled
            } else {
                NSWindowStyleMask::Borderless | NSWindowStyleMask::Resizable
            };
            if !resizable {
                new_mask &= !NSWindowStyleMask::Resizable;
            }
            new_mask
        };
        self.set_style_mask(new_mask);
    }

    #[inline]
    pub fn is_decorated(&self) -> bool {
        self.ivars().decorations.get()
    }

    #[inline]
    pub fn set_window_level(&self, level: WindowLevel) {
        let level = match level {
            WindowLevel::AlwaysOnTop => ffi::kCGFloatingWindowLevel as NSWindowLevel,
            WindowLevel::AlwaysOnBottom => (ffi::kCGNormalWindowLevel - 1) as NSWindowLevel,
            WindowLevel::Normal => ffi::kCGNormalWindowLevel as NSWindowLevel,
        };
        self.window().setLevel(level);
    }

    #[inline]
    pub fn set_window_icon(&self, _icon: Option<Icon>) {
        // macOS doesn't have window icons. Though, there is
        // `setRepresentedFilename`, but that's semantically distinct and should
        // only be used when the window is in some way representing a specific
        // file/directory. For instance, Terminal.app uses this for the CWD.
        // Anyway, that should eventually be implemented as
        // `WindowAttributesExt::with_represented_file` or something, and doesn't
        // have anything to do with `set_window_icon`.
        // https://developer.apple.com/library/content/documentation/Cocoa/Conceptual/WinPanel/Tasks/SettingWindowTitle.html
    }

    #[inline]
    pub fn set_ime_cursor_area(&self, spot: Position, size: Size) {
        let scale_factor = self.scale_factor();
        let logical_spot = spot.to_logical(scale_factor);
        let logical_spot = NSPoint::new(logical_spot.x, logical_spot.y);

        let size = size.to_logical(scale_factor);
        let size = NSSize::new(size.width, size.height);

        self.view().set_ime_cursor_area(logical_spot, size);
    }

    #[inline]
    pub fn set_ime_allowed(&self, allowed: bool) {
        self.view().set_ime_allowed(allowed);
    }

    #[inline]
    pub fn set_ime_purpose(&self, _purpose: ImePurpose) {}

    #[inline]
    pub fn reset_ime(&self) {
        self.view().reset_ime();
    }

    #[inline]
    pub fn reset_ime_with_request(&self, request_id: u64) {
        self.view().reset_ime_with_request(request_id);
    }

    #[inline]
    pub fn focus_window(&self) {
        let mtm = MainThreadMarker::from(self);
        let is_minimized = self.window().isMiniaturized();
        let is_visible = self.window().isVisible();

        if !is_minimized && is_visible {
            #[allow(deprecated)]
            NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
            self.window().makeKeyAndOrderFront(None);
        }
    }

    #[inline]
    pub fn request_user_attention(&self, request_type: Option<UserAttentionType>) {
        let mtm = MainThreadMarker::from(self);
        let ns_request_type = request_type.map(|ty| match ty {
            UserAttentionType::Critical => NSRequestUserAttentionType::NSCriticalRequest,
            UserAttentionType::Informational => NSRequestUserAttentionType::NSInformationalRequest,
        });
        if let Some(ty) = ns_request_type {
            NSApplication::sharedApplication(mtm).requestUserAttention(ty);
        }
    }

    #[inline]
    // Allow directly accessing the current monitor internally without unwrapping.
    pub(crate) fn current_monitor_inner(&self) -> Option<MonitorHandle> {
        let display_id = get_display_id(&*self.window().screen()?);
        if let Some(monitor) = MonitorHandle::new(display_id) {
            Some(monitor)
        } else {
            // NOTE: Display ID was just fetched from live NSScreen, but can still result in `None`
            // with certain Thunderbolt docked monitors.
            warn!(display_id, "got screen with invalid display ID");
            None
        }
    }

    #[inline]
    pub fn current_monitor(&self) -> Option<MonitorHandle> {
        self.current_monitor_inner()
    }

    #[inline]
    pub fn available_monitors(&self) -> VecDeque<MonitorHandle> {
        monitor::available_monitors()
    }

    #[inline]
    pub fn primary_monitor(&self) -> Option<MonitorHandle> {
        let monitor = monitor::primary_monitor();
        Some(monitor)
    }

    #[cfg(feature = "rwh_04")]
    #[inline]
    pub fn raw_window_handle_rwh_04(&self) -> rwh_04::RawWindowHandle {
        let mut window_handle = rwh_04::AppKitHandle::empty();
        window_handle.ns_window = self.window() as *const WinitWindow as *mut _;
        window_handle.ns_view = Retained::as_ptr(&self.view()) as *mut _;
        rwh_04::RawWindowHandle::AppKit(window_handle)
    }

    #[cfg(feature = "rwh_05")]
    #[inline]
    pub fn raw_window_handle_rwh_05(&self) -> rwh_05::RawWindowHandle {
        let mut window_handle = rwh_05::AppKitWindowHandle::empty();
        window_handle.ns_window = self.window() as *const WinitWindow as *mut _;
        window_handle.ns_view = Retained::as_ptr(&self.view()) as *mut _;
        rwh_05::RawWindowHandle::AppKit(window_handle)
    }

    #[cfg(feature = "rwh_05")]
    #[inline]
    pub fn raw_display_handle_rwh_05(&self) -> rwh_05::RawDisplayHandle {
        rwh_05::RawDisplayHandle::AppKit(rwh_05::AppKitDisplayHandle::empty())
    }

    #[cfg(feature = "rwh_06")]
    #[inline]
    pub fn raw_window_handle_rwh_06(&self) -> rwh_06::RawWindowHandle {
        let window_handle = rwh_06::AppKitWindowHandle::new({
            let ptr = Retained::as_ptr(&self.view()) as *mut _;
            std::ptr::NonNull::new(ptr).expect("Retained<T> should never be null")
        });
        rwh_06::RawWindowHandle::AppKit(window_handle)
    }

    fn toggle_style_mask(&self, mask: NSWindowStyleMask, on: bool) {
        let current_style_mask = self.window().styleMask();
        if on {
            self.set_style_mask(current_style_mask | mask);
        } else {
            self.set_style_mask(current_style_mask & !mask);
        }
    }

    #[inline]
    pub fn has_focus(&self) -> bool {
        self.window().isKeyWindow()
    }

    pub fn theme(&self) -> Option<Theme> {
        unsafe { self.window().appearance() }
            .map(|appearance| appearance_to_theme(&appearance))
            .or_else(|| {
                let mtm = MainThreadMarker::from(self);
                let app = NSApplication::sharedApplication(mtm);

                if app.respondsToSelector(sel!(effectiveAppearance)) {
                    Some(super::window_delegate::appearance_to_theme(&app.effectiveAppearance()))
                } else {
                    Some(Theme::Light)
                }
            })
    }

    pub fn set_theme(&self, theme: Option<Theme>) {
        unsafe { self.window().setAppearance(theme_to_appearance(theme).as_deref()) };
    }

    #[inline]
    pub fn set_content_protected(&self, protected: bool) {
        self.window().setSharingType(if protected {
            NSWindowSharingType::NSWindowSharingNone
        } else {
            NSWindowSharingType::NSWindowSharingReadOnly
        })
    }

    pub fn title(&self) -> String {
        self.window().title().to_string()
    }

    pub fn reset_dead_keys(&self) {
        // (Artur) I couldn't find a way to implement this.
    }
}

fn restore_and_release_display(monitor: &MonitorHandle) {
    let available_monitors = monitor::available_monitors();
    if available_monitors.contains(monitor) {
        unsafe {
            ffi::CGRestorePermanentDisplayConfiguration();
            assert_eq!(ffi::CGDisplayRelease(monitor.native_identifier()), ffi::kCGErrorSuccess);
        };
    } else {
        warn!(
            monitor = monitor.name(),
            "Tried to restore exclusive fullscreen on a monitor that is no longer available"
        );
    }
}

impl WindowExtMacOS for WindowDelegate {
    #[inline]
    fn simple_fullscreen(&self) -> bool {
        self.ivars().is_simple_fullscreen.get()
    }

    #[inline]
    fn set_simple_fullscreen(&self, fullscreen: bool) -> bool {
        let mtm = MainThreadMarker::from(self);

        let app = NSApplication::sharedApplication(mtm);
        let ivars = self.ivars();
        let is_native_fullscreen = ivars.fullscreen.borrow().is_some();
        let is_simple_fullscreen = ivars.is_simple_fullscreen.get();

        // Do nothing if native fullscreen is active, or a native transition is waiting to start
        // or running.
        if is_native_fullscreen
            || fullscreen_change_must_wait(
                ivars.in_fullscreen_transition.get(),
                &ivars.fullscreen_toggle,
            )
            || (fullscreen && is_simple_fullscreen)
            || (!fullscreen && !is_simple_fullscreen)
        {
            return false;
        }

        if fullscreen {
            // Remember the original window's settings
            // Exclude title bar
            self.ivars()
                .standard_frame
                .set(Some(self.window().contentRectForFrameRect(self.window().frame())));
            self.ivars().saved_style.set(Some(self.window().styleMask()));
            self.ivars().save_presentation_opts.set(Some(app.presentationOptions()));

            // Tell our window's state that we're in fullscreen
            self.ivars().is_simple_fullscreen.set(true);

            // Simulate pre-Lion fullscreen by hiding the dock and menu bar
            let presentation_options = if self.is_borderless_game() {
                NSApplicationPresentationOptions::NSApplicationPresentationHideDock
                    | NSApplicationPresentationOptions::NSApplicationPresentationHideMenuBar
            } else {
                NSApplicationPresentationOptions::NSApplicationPresentationAutoHideDock
                    | NSApplicationPresentationOptions::NSApplicationPresentationAutoHideMenuBar
            };
            app.setPresentationOptions(presentation_options);

            // Hide the titlebar
            self.toggle_style_mask(NSWindowStyleMask::Titled, false);

            // Set the window frame to the screen frame size
            let screen = self.window().screen().expect("expected screen to be available");
            self.window().setFrame_display(screen.frame(), true);

            // Fullscreen windows can't be resized, minimized, or moved
            self.toggle_style_mask(NSWindowStyleMask::Miniaturizable, false);
            self.toggle_style_mask(NSWindowStyleMask::Resizable, false);
            self.window().setMovable(false);
        } else {
            let new_mask = self.saved_style();
            self.ivars().is_simple_fullscreen.set(false);

            let save_presentation_opts = self.ivars().save_presentation_opts.get();
            let frame = self.ivars().standard_frame.get().unwrap_or(DEFAULT_STANDARD_FRAME);

            if let Some(presentation_opts) = save_presentation_opts {
                app.setPresentationOptions(presentation_opts);
            }

            self.window().setFrame_display(frame, true);
            self.window().setMovable(true);
            self.set_style_mask(new_mask);
        }

        true
    }

    #[inline]
    fn has_shadow(&self) -> bool {
        self.window().hasShadow()
    }

    #[inline]
    fn set_has_shadow(&self, has_shadow: bool) {
        self.window().setHasShadow(has_shadow)
    }

    #[inline]
    fn set_tabbing_identifier(&self, identifier: &str) {
        self.window().setTabbingIdentifier(&NSString::from_str(identifier))
    }

    #[inline]
    fn tabbing_identifier(&self) -> String {
        self.window().tabbingIdentifier().to_string()
    }

    #[inline]
    fn select_next_tab(&self) {
        self.window().selectNextTab(None)
    }

    #[inline]
    fn select_previous_tab(&self) {
        unsafe { self.window().selectPreviousTab(None) }
    }

    #[inline]
    fn select_tab_at_index(&self, index: usize) {
        if let Some(group) = self.window().tabGroup() {
            if let Some(windows) = unsafe { self.window().tabbedWindows() } {
                if index < windows.len() {
                    group.setSelectedWindow(Some(&windows[index]));
                }
            }
        }
    }

    #[inline]
    fn num_tabs(&self) -> usize {
        unsafe { self.window().tabbedWindows() }.map(|windows| windows.len()).unwrap_or(1)
    }

    fn is_document_edited(&self) -> bool {
        self.window().isDocumentEdited()
    }

    fn set_document_edited(&self, edited: bool) {
        self.window().setDocumentEdited(edited)
    }

    fn set_option_as_alt(&self, option_as_alt: OptionAsAlt) {
        self.view().set_option_as_alt(option_as_alt);
    }

    fn option_as_alt(&self) -> OptionAsAlt {
        self.view().option_as_alt()
    }

    fn set_borderless_game(&self, borderless_game: bool) {
        self.ivars().is_borderless_game.set(borderless_game);
    }

    fn is_borderless_game(&self) -> bool {
        self.ivars().is_borderless_game.get()
    }

    fn take_ime_delete_surrounding(&self) -> Option<ImeDeleteSurrounding> {
        self.view().take_ime_delete_surrounding()
    }
}

const DEFAULT_STANDARD_FRAME: NSRect =
    NSRect::new(NSPoint::new(50.0, 50.0), NSSize::new(800.0, 600.0));

fn dark_appearance_name() -> &'static NSString {
    // Don't use the static `NSAppearanceNameDarkAqua` to allow linking on macOS < 10.14
    ns_string!("NSAppearanceNameDarkAqua")
}

pub fn appearance_to_theme(appearance: &NSAppearance) -> Theme {
    let best_match = appearance.bestMatchFromAppearancesWithNames(&NSArray::from_id_slice(&[
        unsafe { NSAppearanceNameAqua.copy() },
        dark_appearance_name().copy(),
    ]));
    if let Some(best_match) = best_match {
        if *best_match == *dark_appearance_name() {
            Theme::Dark
        } else {
            Theme::Light
        }
    } else {
        warn!(?appearance, "failed to determine the theme of the appearance");
        // Default to light in this case
        Theme::Light
    }
}

fn theme_to_appearance(theme: Option<Theme>) -> Option<Retained<NSAppearance>> {
    let appearance = match theme? {
        Theme::Light => unsafe { NSAppearance::appearanceNamed(NSAppearanceNameAqua) },
        Theme::Dark => NSAppearance::appearanceNamed(dark_appearance_name()),
    };
    if let Some(appearance) = appearance {
        Some(appearance)
    } else {
        warn!(?theme, "could not find appearance for theme");
        // Assume system appearance in this case
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toggle(previous: Option<Fullscreen>) -> FullscreenToggle {
        FullscreenToggle { previous, presentation_options: None, started: false }
    }

    #[test]
    fn a_transition_that_starts_while_the_toggle_is_sent_starts_it() {
        let state = FullscreenToggleState::default();
        let timeout_scheduled = Cell::new(false);
        let started_during_send = Cell::new(false);
        state.send(
            toggle(None),
            || timeout_scheduled.set(true),
            || {
                assert!(timeout_scheduled.get(), "the timeout is scheduled before the toggle");
                started_during_send.set(state.start());
            },
        );
        assert!(started_during_send.get(), "the toggle is recorded before it is sent");
        assert!(!state.is_waiting());
        assert!(state.time_out().is_none(), "a started toggle doesn't time out");
        assert!(state.finish().is_some(), "the end of the transition removes the toggle");
    }

    #[test]
    fn a_toggle_waits_until_its_transition_starts_or_times_out() {
        let state = FullscreenToggleState::default();
        state.send(toggle(None), || (), || ());
        assert!(state.is_waiting(), "a later change waits for the transition");
        assert!(state.time_out().is_some());
        assert!(!state.is_waiting());
        assert!(state.time_out().is_none(), "a toggle times out once");
        assert!(!state.start(), "a late notification finds no waiting toggle");
    }

    #[test]
    fn a_failed_transition_finds_the_started_toggle() {
        let state = FullscreenToggleState::default();
        let options = NSApplicationPresentationOptions::NSApplicationPresentationHideDock;
        state.send(
            FullscreenToggle {
                previous: None,
                presentation_options: Some(options),
                started: false,
            },
            || (),
            || (),
        );
        assert!(state.start());
        assert!(!state.start(), "a second notification doesn't start it again");
        let toggle = state.finish().expect("the started toggle is kept until the transition ends");
        assert_eq!(toggle.presentation_options, Some(options));
        assert!(state.finish().is_none());
    }

    #[test]
    fn an_ignored_enter_is_undone_instead_of_toggled_back() {
        // `set_fullscreen` recorded borderless fullscreen and sent the toggle; the window stayed
        // windowed. A waiting exit then matches the window and sends no second toggle.
        let entered = Fullscreen::Borderless(None);
        assert_eq!(unstarted_toggle(Some(&entered), None, false), UnstartedToggle::EnterIgnored);
    }

    #[test]
    fn an_ignored_exit_keeps_the_fullscreen_state_the_window_is_in() {
        let previous = Fullscreen::Borderless(None);
        assert_eq!(
            unstarted_toggle(None, Some(previous.clone()), true),
            UnstartedToggle::ExitIgnored(Some(previous)),
        );
    }

    #[test]
    fn failed_exit_keeps_borderless_or_uses_the_current_monitor_without_a_previous_state() {
        assert_eq!(
            fullscreen_after_failed_exit(Some(Fullscreen::Borderless(None))),
            FullscreenAfterFailedExit::KeepBorderless(None),
        );
        assert_eq!(
            fullscreen_after_failed_exit(None),
            FullscreenAfterFailedExit::UseCurrentMonitor { restore_presentation_options: false },
        );
    }

    /// A pending enter can need cleanup even without saved presentation options.
    #[test]
    fn closing_undoes_a_pending_enter() {
        use FullscreenCleanupOnClose::UndoEnter;
        use RecordedFullscreen::{Borderless, Windowed};

        assert_eq!(
            fullscreen_cleanup_on_close(Some(toggle(None)), Borderless),
            Some(UndoEnter(None))
        );
        let started = FullscreenToggle { started: true, ..toggle(None) };
        assert_eq!(fullscreen_cleanup_on_close(Some(started), Borderless), Some(UndoEnter(None)));
        let exit = toggle(Some(Fullscreen::Borderless(None)));
        assert_eq!(fullscreen_cleanup_on_close(Some(exit), Borderless), None);
        assert_eq!(fullscreen_cleanup_on_close(Some(toggle(None)), Windowed), None);
        assert_eq!(fullscreen_cleanup_on_close(None, Borderless), None);

        let options = NSApplicationPresentationOptions::NSApplicationPresentationHideDock;
        let retry = FullscreenToggle { presentation_options: Some(options), ..toggle(None) };
        assert_eq!(
            fullscreen_cleanup_on_close(Some(retry), Borderless),
            Some(UndoEnter(Some(options))),
            "a pending initial fullscreen retry needs cleanup",
        );
    }

    /// Once the transition into exclusive fullscreen has ended, no toggle is recorded, and the
    /// closing window still holds the display it captured.
    #[test]
    fn closing_releases_the_display_of_exclusive_fullscreen() {
        use FullscreenCleanupOnClose::{ReleaseDisplay, UndoEnter};
        use RecordedFullscreen::Exclusive;

        assert_eq!(fullscreen_cleanup_on_close(None, Exclusive), Some(ReleaseDisplay));
        // A toggle that isn't an enter undoes nothing, so the display is still released.
        let exit = toggle(Some(Fullscreen::Borderless(None)));
        assert_eq!(fullscreen_cleanup_on_close(Some(exit), Exclusive), Some(ReleaseDisplay));
        // `set_fullscreen` released the display before it sent an exit from exclusive
        // fullscreen and recorded the window as windowed, so closing during that exit doesn't
        // release it again. Any `previous` marks the toggle as an exit; a test can't build the
        // video mode of an exclusive one.
        let exit = toggle(Some(Fullscreen::Borderless(None)));
        assert_eq!(fullscreen_cleanup_on_close(Some(exit), RecordedFullscreen::Windowed), None);
        // Undoing a pending enter releases the display itself, so it isn't released twice.
        assert_eq!(
            fullscreen_cleanup_on_close(Some(toggle(None)), Exclusive),
            Some(UndoEnter(None))
        );
    }

    /// An exit that `set_fullscreen` didn't ask for, such as one from the Exit Full Screen menu
    /// item, finds the window still recorded as exclusive.
    #[test]
    fn an_exit_from_exclusive_fullscreen_releases_the_display_once() {
        assert!(exit_releases_exclusive_display(RecordedFullscreen::Exclusive));
        // `set_fullscreen` released the display before it asked for the exit.
        assert!(!exit_releases_exclusive_display(RecordedFullscreen::Windowed));
        assert!(!exit_releases_exclusive_display(RecordedFullscreen::Borderless));

        // The exit is recorded with the state it left, as one from `set_fullscreen` is. Any
        // `previous` stands in for exclusive fullscreen, whose video mode a test can't build.
        let previous = Some(Fullscreen::Borderless(None));
        let state = FullscreenToggleState::default();
        state.send(native_exit_toggle(previous.clone()), || (), || ());
        assert!(!state.is_waiting(), "a later change doesn't wait for a timeout");
        assert!(state.time_out().is_none(), "the exit's transition has already started");
        let exit = state.finish().expect("a failed exit finds the state the window left");
        assert_eq!(exit.previous, previous);
        // Closing during the exit releases nothing more: the window is recorded as windowed.
        assert_eq!(fullscreen_cleanup_on_close(Some(exit), RecordedFullscreen::Windowed), None);
    }

    #[test]
    fn exclusive_fullscreen_on_another_monitor_releases_the_old_display() {
        assert_eq!(exclusive_monitor_to_release(Some(1), &2), Some(1));
        // A new video mode on the same monitor keeps the display captured.
        assert_eq!(exclusive_monitor_to_release(Some(1), &1), None);
        assert_eq!(exclusive_monitor_to_release(None, &1), None);
    }

    #[test]
    fn a_toggle_the_window_followed_without_notifications_is_recognized() {
        let entered = Fullscreen::Borderless(None);
        assert_eq!(unstarted_toggle(Some(&entered), None, true), UnstartedToggle::Entered);
        assert_eq!(unstarted_toggle(None, Some(entered), false), UnstartedToggle::Exited);
    }

    #[test]
    fn only_the_initial_fullscreen_is_retried_and_a_waiting_change_replaces_it() {
        assert_eq!(after_failed_enter(true, false), AfterFailedEnter::Retry);
        assert_eq!(after_failed_enter(true, true), AfterFailedEnter::Abandon);
        assert_eq!(after_failed_enter(false, false), AfterFailedEnter::Abandon);
    }

    #[test]
    fn an_initial_fullscreen_that_sent_no_toggle_is_not_retried() {
        let state = FullscreenToggleState::default();
        assert!(!initial_fullscreen_sent(true, &state), "set_fullscreen returned early");
        assert_eq!(
            after_failed_enter(initial_fullscreen_sent(true, &state), false),
            AfterFailedEnter::Abandon,
        );

        state.send(toggle(None), || (), || ());
        assert!(initial_fullscreen_sent(true, &state));
        assert!(!initial_fullscreen_sent(false, &state));
        assert!(state.start());
        assert!(initial_fullscreen_sent(true, &state), "a started toggle is still recorded");
        assert!(state.finish().is_some());
        assert!(!initial_fullscreen_sent(true, &state), "the toggle ended before the check");

        let retry_scheduled = Cell::new(false);
        state.send(toggle(None), || retry_scheduled.set(true), || ());
        assert!(retry_scheduled.get());
        assert!(initial_fullscreen_sent(true, &state), "a scheduled retry is recorded");
    }

    #[test]
    fn a_maximize_waits_while_fullscreen_is_recorded_or_a_transition_is_pending() {
        let state = FullscreenToggleState::default();
        assert!(!fullscreen_pending(false, false, &state));
        assert!(fullscreen_pending(true, false, &state));
        assert!(fullscreen_pending(false, true, &state), "a running exit");

        // `set_fullscreen(None)` cleared the recorded state and sent the toggle out.
        state.send(toggle(Some(Fullscreen::Borderless(None))), || (), || ());
        assert!(fullscreen_pending(false, false, &state), "an exit waiting to start");
        assert!(state.time_out().is_some());
        assert!(!fullscreen_pending(false, false, &state), "the toggle timed out");
    }

    #[test]
    fn an_enter_set_fullscreen_sent_keeps_the_maximized_state_recorded_for_it() {
        let zoom_reads = Cell::new(0);
        let is_zoomed = |zoomed| {
            let zoom_reads = &zoom_reads;
            move || {
                zoom_reads.set(zoom_reads.get() + 1);
                zoomed
            }
        };
        // `set_maximized(true)` while the enter waited; the window isn't zoomed yet.
        assert!(maximized_on_enter(true, true, is_zoomed(false)));
        assert!(!maximized_on_enter(true, false, is_zoomed(true)));
        assert_eq!(zoom_reads.get(), 0, "the window's zoom isn't read");

        // An enter from the fullscreen button records the window's zoom.
        assert!(maximized_on_enter(false, false, is_zoomed(true)));
        assert!(!maximized_on_enter(false, true, is_zoomed(false)));
        assert_eq!(zoom_reads.get(), 2);
    }

    #[test]
    fn set_maximized_records_every_request_while_fullscreen_is_pending() {
        let zoom_reads = Cell::new(0);
        let is_zoomed = |zoomed| {
            let zoom_reads = &zoom_reads;
            move || {
                zoom_reads.set(zoom_reads.get() + 1);
                zoomed
            }
        };
        // A zoomed window entering fullscreen: `set_maximized(false)` then `set_maximized(true)`.
        // The second request matches the window's zoom but must still replace the first.
        assert_eq!(maximize_action(true, false, is_zoomed(true)), MaximizeAction::Record);
        assert_eq!(maximize_action(true, true, is_zoomed(true)), MaximizeAction::Record);
        assert_eq!(zoom_reads.get(), 0, "the window's zoom isn't read while fullscreen is pending");

        assert_eq!(maximize_action(false, true, is_zoomed(true)), MaximizeAction::Keep);
        assert_eq!(maximize_action(false, false, is_zoomed(false)), MaximizeAction::Keep);
        assert_eq!(maximize_action(false, true, is_zoomed(false)), MaximizeAction::Zoom);
        assert_eq!(maximize_action(false, false, is_zoomed(true)), MaximizeAction::Zoom);
        assert_eq!(zoom_reads.get(), 4);
    }

    /// Checks when a fullscreen change must wait for a toggle or retry.
    #[test]
    fn fullscreen_changes_wait_for_pending_and_running_transitions() {
        let state = FullscreenToggleState::default();
        let sent = Cell::new(false);
        state.send(toggle(None), || (), || sent.set(true));
        assert!(sent.get());
        assert!(fullscreen_change_must_wait(false, &state));

        assert!(state.start());
        assert!(fullscreen_change_must_wait(true, &state));

        assert!(state.finish().is_some());
        assert!(!fullscreen_change_must_wait(false, &state));

        state.send(toggle(None), || (), || ());
        assert!(state.time_out().is_some());
        assert!(!fullscreen_change_must_wait(false, &state));

        let retry_scheduled = Cell::new(false);
        state.send(toggle(None), || retry_scheduled.set(true), || ());
        assert!(retry_scheduled.get());
        assert!(fullscreen_change_must_wait(false, &state));
    }
}
