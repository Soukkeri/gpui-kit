//! Fallback popup menu for platforms without an OS-native popup (e.g. Linux).
//!
//! It renders gpui-component's drawn [`PopupMenu`] through an overlay held by
//! [`Root`]. Unlike a real native menu it is clipped to the window, but it keeps
//! the [`super::NativeMenu`] API working on every platform.

use gpui::{
    App, Context, DismissEvent, Entity, FocusHandle, Focusable, IntoElement, ParentElement, Pixels,
    Point, Render, Subscription, Window, anchored, deferred, div, px,
};

use crate::menu::{PopupMenu, PopupMenuItem};
use crate::root::Root;

use super::NativeMenuItem;

/// Overlay held by [`Root`] that renders the active fallback popup menu, if any.
pub(crate) struct FallbackMenuOverlay {
    active: Option<ActiveMenu>,
}

struct ActiveMenu {
    menu: Entity<PopupMenu>,
    position: Point<Pixels>,
    _subscriptions: Vec<Subscription>,
}

impl FallbackMenuOverlay {
    pub(crate) fn new() -> Self {
        Self { active: None }
    }

    /// Build a [`PopupMenu`] from `items` and show it anchored at `position`.
    ///
    /// `action_context` is the focus handle the selected action is dispatched
    /// to, matching the native backends (which dispatch to the window's focus).
    #[allow(dead_code)] // Only used where the native menu falls back (e.g. Linux).
    fn show(
        &mut self,
        items: Vec<NativeMenuItem>,
        position: Point<Pixels>,
        action_context: Option<FocusHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let menu = build_popup(items, action_context, window, cx);
        self.show_menu(menu, position, window, cx);
    }

    /// Show a menu that is built already, anchored at `position`.
    fn show_menu(
        &mut self,
        menu: Entity<PopupMenu>,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        menu.focus_handle(cx).focus(window, cx);
        self.put(menu, position, Vec::new(), cx);
    }

    /// Show a menu that leaves the keyboard where it is, as a menu the
    /// operating system draws does. A text field that lost it would settle: a
    /// rename box closes on blur, a grid's cell commits, a file saves itself.
    /// The menu hears its keys before anything else does instead.
    fn show_beside_focus(
        &mut self,
        menu: Entity<PopupMenu>,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        menu.update(cx, |menu, _| menu.leave_focus());
        let shown_in = window.window_handle();
        let held = window.focused(cx);
        let keys = cx.intercept_keystrokes({
            let menu = menu.downgrade();
            let held = held.clone();
            move |event, window, cx| {
                if window.window_handle() != shown_in {
                    return;
                }
                // The field went without a press (its file was closed for it):
                // the menu goes too, and the key is not the menu's to keep.
                let there = window.focused(cx) == held;
                _ = menu.update(cx, |menu, cx| {
                    if there {
                        menu.key_beside_focus(&event.keystroke, window, cx);
                    } else {
                        cx.emit(DismissEvent);
                    }
                });
            }
        });
        let left = held.map(|held| {
            cx.on_blur(&held, window, |this, _, cx| {
                if this.active.take().is_some() {
                    cx.notify();
                }
            })
        });
        let away = cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() && this.active.take().is_some() {
                cx.notify();
            }
        });
        self.put(
            menu,
            position,
            [Some(keys), Some(away), left]
                .into_iter()
                .flatten()
                .collect(),
            cx,
        );
    }

    fn put(
        &mut self,
        menu: Entity<PopupMenu>,
        position: Point<Pixels>,
        mut subscriptions: Vec<Subscription>,
        cx: &mut Context<Self>,
    ) {
        subscriptions.push(cx.subscribe(&menu, |this, _, _: &DismissEvent, cx| {
            this.active = None;
            cx.notify();
        }));
        self.active = Some(ActiveMenu {
            menu,
            position,
            _subscriptions: subscriptions,
        });
        cx.notify();
    }
}

/// Recursively build a [`PopupMenu`] entity from native menu items.
#[allow(dead_code)] // Only used where the native menu falls back (e.g. Linux).
fn build_popup(
    items: Vec<NativeMenuItem>,
    action_context: Option<FocusHandle>,
    window: &mut Window,
    cx: &mut App,
) -> Entity<PopupMenu> {
    PopupMenu::build(window, cx, move |mut menu, window, cx| {
        if let Some(handle) = action_context.clone() {
            menu = menu.action_context(handle);
        }
        for item in items {
            menu = match item {
                NativeMenuItem::Separator => menu.separator(),
                NativeMenuItem::Item {
                    label,
                    disabled,
                    checked,
                    icon: Some(icon),
                    action: Some(action),
                } => menu.item(
                    PopupMenuItem::new(label)
                        .icon(*icon)
                        .action(action)
                        .disabled(disabled)
                        .checked(checked),
                ),
                NativeMenuItem::Item {
                    label,
                    disabled,
                    checked,
                    icon: None,
                    action: Some(action),
                } => menu.menu_with_check_and_disabled(label, checked, action, disabled),
                NativeMenuItem::Item { action: None, .. } => menu,
                NativeMenuItem::Submenu {
                    label,
                    disabled,
                    items,
                } => {
                    let submenu = build_popup(items, action_context.clone(), window, cx);
                    menu.item(PopupMenuItem::submenu(label, submenu).disabled(disabled))
                }
            };
        }
        menu
    })
}

impl Render for FallbackMenuOverlay {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let mut root = div();
        if let Some(active) = self.active.as_ref() {
            root = root.child(
                deferred(
                    anchored()
                        .position(active.position)
                        .snap_to_window_with_margin(px(8.))
                        .child(active.menu.clone()),
                )
                .with_priority(gpui_base::POPUP_PRIORITY),
            );
        }
        root
    }
}

/// Whether a menu stands in [`Root`]'s overlay.
pub(crate) fn is_shown(window: &mut Window, cx: &mut App) -> bool {
    Root::native_menu_overlay(window, cx).is_some_and(|overlay| overlay.read(cx).active.is_some())
}

/// Show a drawn menu through [`Root`]'s overlay. The keyboard stays where it
/// is, and the chords beside the items are looked up there.
pub(crate) fn show_drawn(
    position: Point<Pixels>,
    window: &mut Window,
    cx: &mut App,
    build: impl FnOnce(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu,
) {
    let action_context = window.focused(cx);
    let Some(overlay) = Root::native_menu_overlay(window, cx) else {
        return;
    };
    let menu = PopupMenu::build(window, cx, move |menu, window, cx| {
        let menu = match action_context {
            Some(handle) => menu.action_context(handle),
            None => menu,
        };
        build(menu, window, cx)
    });
    overlay.update(cx, |overlay, cx| {
        overlay.show_beside_focus(menu, position, window, cx);
    });
}

/// Show the fallback popup menu through [`Root`]'s overlay.
#[allow(dead_code)] // Only called where the native menu falls back (e.g. Linux).
pub(super) fn show(
    items: Vec<NativeMenuItem>,
    position: Point<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    let action_context = window.focused(cx);
    let Some(overlay) = Root::native_menu_overlay(window, cx) else {
        return;
    };
    overlay.update(cx, |overlay, cx| {
        overlay.show(items, position, action_context, window, cx);
    });
}
