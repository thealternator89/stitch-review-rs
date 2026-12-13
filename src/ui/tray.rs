use tokio::sync::mpsc;
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};

use crate::branding::TrayVisualState;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrayAnchor {
    pub rect_x: f64,
    pub rect_y: f64,
    pub rect_w: f64,
    pub rect_h: f64,
    pub click_x: Option<f64>,
    pub click_y: Option<f64>,
}

impl TrayAnchor {
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub fn from_tray_rect(rect: tray_icon::Rect, click_pos: Option<(f64, f64)>) -> Self {
        Self {
            rect_x: rect.position.x,
            rect_y: rect.position.y,
            rect_w: rect.size.width as f64,
            rect_h: rect.size.height as f64,
            click_x: click_pos.map(|(x, _)| x),
            click_y: click_pos.map(|(_, y)| y),
        }
    }

    pub fn is_valid(&self) -> bool {
        self.rect_w > 0.0 && self.rect_h > 0.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TrayAction {
    TogglePopup(Option<TrayAnchor>),
    OpenPopup,
    OpenSettings,
    CheckForUpdates,
    OpenWizard,
    Quit,
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use super::*;
    use crate::branding::build_tray_icon;
    use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

    pub struct PlatformTray {
        tray_icon: TrayIcon,
    }

    impl PlatformTray {
        pub fn new(menu: &Menu, action_tx: mpsc::UnboundedSender<TrayAction>) -> anyhow::Result<Self> {
            let icon = build_tray_icon(TrayVisualState::Idle)?;
            let tray_icon = TrayIconBuilder::new()
                .with_menu(Box::new(menu.clone()))
                .with_menu_on_left_click(false)
                .with_icon(icon)
                .with_tooltip("Stitch Review")
                .build()?;

            TrayIconEvent::set_event_handler(Some(move |event| {
                if let TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    position,
                    rect,
                    ..
                } = event
                {
                    let anchor = TrayAnchor::from_tray_rect(rect, Some((position.x, position.y)));
                    let _ = action_tx.send(TrayAction::TogglePopup(Some(anchor)));
                }
            }));

            Ok(Self { tray_icon })
        }

        pub fn set_icon(&mut self, state: TrayVisualState) {
            if let Ok(icon) = build_tray_icon(state) {
                let _ = self.tray_icon.set_icon(Some(icon));
            }
        }

        pub fn set_tooltip(&mut self, tooltip: &str) {
            let _ = self.tray_icon.set_tooltip(Some(tooltip));
        }

        pub fn rect(&self) -> Option<TrayAnchor> {
            self.tray_icon
                .rect()
                .map(|r| TrayAnchor::from_tray_rect(r, None))
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use crate::branding::{encode_rgba_to_png, render_app_icon_rgba};
    use anyhow::Context as _;
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::{AnyThread, DefinedClass as _, MainThreadOnly, define_class, msg_send, sel};
    use objc2_app_kit::{
        NSApplication, NSCellImagePosition, NSEventMask, NSEventModifierFlags, NSEventType,
        NSImage, NSMenu, NSScreen, NSStatusBar, NSStatusItem, NSVariableStatusItemLength,
    };
    use objc2_foundation::{MainThreadMarker, NSData, NSObject, NSSize, NSString};
    use tray_icon::menu::ContextMenu as _;

    struct StatusItemTargetIvars {
        status_item: Retained<NSStatusItem>,
        menu: Retained<NSMenu>,
        action_tx: mpsc::UnboundedSender<TrayAction>,
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "StitchReviewStatusItemTarget"]
        #[ivars = StatusItemTargetIvars]
        struct StitchReviewStatusItemTarget;

        impl StitchReviewStatusItemTarget {
            #[unsafe(method(handleStatusItemClick:))]
            fn handle_status_item_click(&self, _sender: Option<&AnyObject>) {
                let mtm = MainThreadMarker::from(self);
                let ivars = self.ivars();

                let is_secondary_click = NSApplication::sharedApplication(mtm)
                    .currentEvent()
                    .is_some_and(|event| {
                        let event_type = event.r#type();
                        let flags = event.modifierFlags();
                        matches!(
                            event_type,
                            NSEventType::RightMouseDown | NSEventType::RightMouseUp
                        ) || (flags.contains(NSEventModifierFlags::Control)
                            && matches!(
                                event_type,
                                NSEventType::LeftMouseDown | NSEventType::LeftMouseUp
                            ))
                    });

                if is_secondary_click {
                    if let Some(button) = ivars.status_item.button(mtm) {
                        ivars.status_item.setMenu(Some(&ivars.menu));
                        unsafe {
                            button.performClick(None);
                        }
                        ivars.status_item.setMenu(None);
                    }
                    return;
                }

                let anchor = status_item_anchor(&ivars.status_item, mtm);
                let _ = ivars.action_tx.send(TrayAction::TogglePopup(anchor));
            }
        }
    );

    pub struct PlatformTray {
        status_item: Retained<NSStatusItem>,
        _target: Retained<StitchReviewStatusItemTarget>,
        mtm: MainThreadMarker,
    }

    impl PlatformTray {
        pub fn new(menu: &Menu, action_tx: mpsc::UnboundedSender<TrayAction>) -> anyhow::Result<Self> {
            let mtm = MainThreadMarker::new()
                .context("TrayController must be created on the main thread")?;

            let ns_menu = unsafe { Retained::retain(menu.ns_menu().cast::<NSMenu>()) }
                .context("Failed to retain native NSMenu for macOS status item")?;

            let status_item = NSStatusBar::systemStatusBar()
                .statusItemWithLength(NSVariableStatusItemLength);

            let button = status_item
                .button(mtm)
                .context("NSStatusItem has no status bar button")?;

            let target = mtm.alloc().set_ivars(StatusItemTargetIvars {
                status_item: status_item.clone(),
                menu: ns_menu,
                action_tx,
            });
            let target: Retained<StitchReviewStatusItemTarget> =
                unsafe { msg_send![super(target), init] };

            let target_obj: &AnyObject = unsafe { &*Retained::as_ptr(&target).cast::<AnyObject>() };
            unsafe {
                button.setTarget(Some(target_obj));
                button.setAction(Some(sel!(handleStatusItemClick:)));
            }
            button.sendActionOn(NSEventMask::LeftMouseDown | NSEventMask::RightMouseDown);

            apply_icon(&status_item, TrayVisualState::Idle, mtm);
            apply_tooltip(&status_item, "Stitch Review", mtm);

            Ok(Self {
                status_item,
                _target: target,
                mtm,
            })
        }

        pub fn set_icon(&mut self, state: TrayVisualState) {
            apply_icon(&self.status_item, state, self.mtm);
        }

        pub fn set_tooltip(&mut self, tooltip: &str) {
            apply_tooltip(&self.status_item, tooltip, self.mtm);
        }

        pub fn rect(&self) -> Option<TrayAnchor> {
            status_item_anchor(&self.status_item, self.mtm)
        }
    }

    impl Drop for PlatformTray {
        fn drop(&mut self) {
            if let Some(button) = self.status_item.button(self.mtm) {
                unsafe {
                    button.setTarget(None);
                    button.setAction(None);
                }
            }
            self.status_item.setMenu(None);
            NSStatusBar::systemStatusBar().removeStatusItem(&self.status_item);
        }
    }

    fn apply_icon(status_item: &NSStatusItem, state: TrayVisualState, mtm: MainThreadMarker) {
        let Some(button) = status_item.button(mtm) else {
            return;
        };
        let rgba = render_app_icon_rgba(32, state);
        let png = encode_rgba_to_png(32, 32, &rgba);
        let data = NSData::with_bytes(&png);
        if let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) {
            image.setSize(NSSize::new(18.0, 18.0));
            image.setTemplate(false);
            button.setImage(Some(&image));
            button.setImagePosition(NSCellImagePosition::ImageOnly);
        }
    }

    fn apply_tooltip(status_item: &NSStatusItem, tooltip: &str, mtm: MainThreadMarker) {
        if let Some(button) = status_item.button(mtm) {
            let tip = NSString::from_str(tooltip);
            button.setToolTip(Some(&tip));
        }
    }

    fn status_item_anchor(status_item: &NSStatusItem, mtm: MainThreadMarker) -> Option<TrayAnchor> {
        let button = status_item.button(mtm)?;
        let window = button.window()?;
        let frame = window.frame();
        let scale = window.backingScaleFactor();
        let screens = NSScreen::screens(mtm);
        if screens.is_empty() {
            return None;
        }
        let primary_screen_h = screens.objectAtIndex(0).frame().size.height;
        super::appkit_frame_to_tray_anchor(
            frame.origin.x,
            frame.origin.y,
            frame.size.width,
            frame.size.height,
            primary_screen_h,
            scale,
        )
    }
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn appkit_frame_to_tray_anchor(
    frame_x: f64,
    frame_y: f64,
    frame_w: f64,
    frame_h: f64,
    primary_screen_h: f64,
    scale: f64,
) -> Option<TrayAnchor> {
    if frame_w <= 0.0 || frame_h <= 0.0 || scale <= 0.0 {
        return None;
    }
    Some(TrayAnchor {
        rect_x: frame_x * scale,
        rect_y: (primary_screen_h - frame_y - frame_h) * scale,
        rect_w: frame_w * scale,
        rect_h: frame_h * scale,
        click_x: None,
        click_y: None,
    })
}

pub struct TrayController {
    platform: platform::PlatformTray,
    last_visual_state: TrayVisualState,
    _menu: Menu,
}

impl TrayController {
    /// Must be called on the main thread inside `gpui_kit::application().run(...)`.
    pub fn new(action_tx: mpsc::UnboundedSender<TrayAction>) -> anyhow::Result<Self> {
        let menu = Menu::new();
        let open_id = MenuId::new("open_stitch_review");
        let settings_id = MenuId::new("open_settings");
        let updates_id = MenuId::new("check_for_updates");
        let wizard_id = MenuId::new("open_wizard");
        let quit_id = MenuId::new("quit_app");

        let open_item = MenuItem::with_id(open_id.clone(), "Open Stitch Review", true, None);
        let settings_item = MenuItem::with_id(settings_id.clone(), "Settings...", true, None);
        let updates_item =
            MenuItem::with_id(updates_id.clone(), "Check for Updates...", true, None);
        let wizard_item = MenuItem::with_id(wizard_id.clone(), "Setup Wizard...", true, None);
        let sep = PredefinedMenuItem::separator();
        let quit_item = MenuItem::with_id(quit_id.clone(), "Quit", true, None);

        menu.append(&open_item)?;
        menu.append(&settings_item)?;
        menu.append(&updates_item)?;
        menu.append(&wizard_item)?;
        menu.append(&sep)?;
        menu.append(&quit_item)?;

        let platform = platform::PlatformTray::new(&menu, action_tx.clone())?;

        let tx_menu = action_tx;
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            if event.id == open_id {
                let _ = tx_menu.send(TrayAction::OpenPopup);
            } else if event.id == settings_id {
                let _ = tx_menu.send(TrayAction::OpenSettings);
            } else if event.id == updates_id {
                let _ = tx_menu.send(TrayAction::CheckForUpdates);
            } else if event.id == wizard_id {
                let _ = tx_menu.send(TrayAction::OpenWizard);
            } else if event.id == quit_id {
                let _ = tx_menu.send(TrayAction::Quit);
            }
        }));

        Ok(Self {
            platform,
            last_visual_state: TrayVisualState::Idle,
            _menu: menu,
        })
    }

    pub fn update_state(&mut self, active_jobs: usize, pending_jobs: usize, has_error: bool) {
        let next_state = if has_error {
            TrayVisualState::Attention
        } else if active_jobs > 0 {
            TrayVisualState::Active
        } else {
            TrayVisualState::Idle
        };

        if next_state != self.last_visual_state {
            self.platform.set_icon(next_state);
            self.last_visual_state = next_state;
        }

        let tooltip = if active_jobs > 0 || pending_jobs > 0 {
            format!("Stitch Review — {active_jobs} reviewing, {pending_jobs} pending")
        } else if has_error {
            "Stitch Review — Attention needed".to_string()
        } else {
            "Stitch Review".to_string()
        };
        self.platform.set_tooltip(&tooltip);
    }

    pub fn rect(&self) -> Option<TrayAnchor> {
        self.platform.rect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::window_manager::compute_anchored_popup_bounds;
    use gpui_kit::{Bounds, point, px, size};

    #[test]
    fn appkit_frame_to_tray_anchor_converts_to_physical_cg_coords_and_anchors_popup() {
        // Primary Retina display: 1512x982 logical, menu bar height 37pt, scale 2.0.
        // Status item at x=1200..1228, top=4..28 in CG -> AppKit bottom-left y = 982 - 28 = 954.
        let anchor = appkit_frame_to_tray_anchor(1200.0, 954.0, 28.0, 24.0, 982.0, 2.0)
            .expect("valid anchor");
        assert!(anchor.is_valid());
        assert_eq!(anchor.rect_x, 2400.0);
        assert_eq!(anchor.rect_y, 8.0);
        assert_eq!(anchor.rect_w, 56.0);
        assert_eq!(anchor.rect_h, 48.0);

        let scale = 2.0;
        let logical_anchor = Bounds::new(
            point(
                px((anchor.rect_x / scale) as f32),
                px((anchor.rect_y / scale) as f32),
            ),
            size(
                px((anchor.rect_w / scale) as f32),
                px((anchor.rect_h / scale) as f32),
            ),
        );
        let full = Bounds::new(point(px(0.), px(0.)), size(px(1512.), px(982.)));
        let vis = Bounds::new(point(px(0.), px(37.)), size(px(1512.), px(945.)));
        let popup = size(px(420.), px(640.));
        let bounds = compute_anchored_popup_bounds(popup, full, vis, Some(logical_anchor), true);
        assert_eq!(bounds.origin.y, px(45.));
        // Centered under x=1200 + 14 = 1214 -> 1214 - 210 = 1004 (fits within 1512 - 420 - 8 = 1084).
        assert_eq!(bounds.origin.x, px(1004.));

        // Invalid dimensions return None.
        assert!(appkit_frame_to_tray_anchor(0.0, 0.0, 0.0, 24.0, 982.0, 2.0).is_none());
        assert!(appkit_frame_to_tray_anchor(0.0, 0.0, 28.0, 24.0, 982.0, 0.0).is_none());
    }
}
