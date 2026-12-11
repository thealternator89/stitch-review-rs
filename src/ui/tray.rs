use tokio::sync::mpsc;
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::branding::{TrayVisualState, build_tray_icon};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    TogglePopup,
    OpenPopup,
    OpenSettings,
    Quit,
}

pub struct TrayController {
    tray_icon: TrayIcon,
    last_visual_state: TrayVisualState,
    _menu: Menu,
}

impl TrayController {
    /// Must be called on the main thread inside `gpui_kit::application().run(...)`.
    pub fn new(action_tx: mpsc::UnboundedSender<TrayAction>) -> anyhow::Result<Self> {
        let menu = Menu::new();
        let open_id = MenuId::new("open_stitch_review");
        let settings_id = MenuId::new("open_settings");
        let quit_id = MenuId::new("quit_app");

        let open_item = MenuItem::with_id(open_id.clone(), "Open Stitch Review", true, None);
        let settings_item = MenuItem::with_id(settings_id.clone(), "Settings...", true, None);
        let sep = PredefinedMenuItem::separator();
        let quit_item = MenuItem::with_id(quit_id.clone(), "Quit", true, None);

        menu.append(&open_item)?;
        menu.append(&settings_item)?;
        menu.append(&sep)?;
        menu.append(&quit_item)?;

        let icon = build_tray_icon(TrayVisualState::Idle)?;
        let tray_icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu.clone()))
            .with_menu_on_left_click(false)
            .with_icon(icon)
            .with_tooltip("Stitch Review")
            .build()?;

        let tx_click = action_tx.clone();
        TrayIconEvent::set_event_handler(Some(move |event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let _ = tx_click.send(TrayAction::TogglePopup);
            }
        }));

        let tx_menu = action_tx;
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            if event.id == open_id {
                let _ = tx_menu.send(TrayAction::OpenPopup);
            } else if event.id == settings_id {
                let _ = tx_menu.send(TrayAction::OpenSettings);
            } else if event.id == quit_id {
                let _ = tx_menu.send(TrayAction::Quit);
            }
        }));

        Ok(Self {
            tray_icon,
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

        if next_state != self.last_visual_state
            && let Ok(icon) = build_tray_icon(next_state)
        {
            let _ = self.tray_icon.set_icon(Some(icon));
            self.last_visual_state = next_state;
        }

        let tooltip = if active_jobs > 0 || pending_jobs > 0 {
            format!("Stitch Review — {active_jobs} reviewing, {pending_jobs} pending")
        } else if has_error {
            "Stitch Review — Attention needed".to_string()
        } else {
            "Stitch Review".to_string()
        };
        let _ = self.tray_icon.set_tooltip(Some(tooltip));
    }
}
