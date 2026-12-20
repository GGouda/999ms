use crossbeam_channel::{Receiver, Sender};
use eframe::egui;
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    ShowWindow,
    ToggleEffect,
    Quit,
}

pub struct TrayController {
    tray: TrayIcon,
    toggle_item: MenuItem,
    icon_clean: Icon,
    icon_lagging: Icon,
    rx: Receiver<TrayCommand>,
    last_lagging: bool,
}

impl TrayController {
    pub fn new(ctx: egui::Context) -> Option<Self> {
        let icon_clean = Icon::from_rgba(make_status_rgba(false), 32, 32).ok()?;
        let icon_lagging = Icon::from_rgba(make_status_rgba(true), 32, 32).ok()?;

        let show_item = MenuItem::new("Show 999ms", true, None);
        let toggle_item = MenuItem::new("Enable Lag Effect", true, None);
        let quit_item = MenuItem::new("Quit", true, None);

        let show_id = show_item.id().clone();
        let toggle_id = toggle_item.id().clone();
        let quit_id = quit_item.id().clone();

        let menu = Menu::new();
        let _ = menu.append(&show_item);
        let _ = menu.append(&toggle_item);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&quit_item);

        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("999ms — Clean Passthrough")
            .with_icon(icon_clean.clone())
            .with_menu_on_left_click(false)
            .build()
            .ok()?;
        let _ = tray.set_visible(false);

        let (tx, rx): (Sender<TrayCommand>, Receiver<TrayCommand>) = crossbeam_channel::unbounded();

        let tx_click = tx.clone();
        let ctx_click = ctx.clone();
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| match event {
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }
            | TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } => {
                let _ = tx_click.send(TrayCommand::ShowWindow);
                ctx_click.request_repaint();
            }
            _ => {}
        }));

        MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |event: MenuEvent| {
            let cmd = map_menu_id(event.id(), &show_id, &toggle_id, &quit_id);
            if let Some(cmd) = cmd {
                let _ = tx.send(cmd);
                ctx.request_repaint();
            }
        })));

        Some(Self {
            tray,
            toggle_item,
            icon_clean,
            icon_lagging,
            rx,
            last_lagging: false,
        })
    }

    pub fn try_recv(&self) -> Option<TrayCommand> {
        self.rx.try_recv().ok()
    }

    pub fn set_visible(&self, visible: bool) {
        let _ = self.tray.set_visible(visible);
    }

    pub fn sync_state(&mut self, lagging: bool, preset_name: &str) {
        if lagging != self.last_lagging {
            let icon = if lagging {
                self.icon_lagging.clone()
            } else {
                self.icon_clean.clone()
            };
            let _ = self.tray.set_icon(Some(icon));
            self.toggle_item.set_text(if lagging {
                "Disable Lag Effect (Clean)"
            } else {
                "Enable Lag Effect"
            });
            self.last_lagging = lagging;
        }
        let tip = if lagging {
            format!("999ms — Lagging ({preset_name})")
        } else {
            "999ms — Clean Passthrough".to_owned()
        };
        let _ = self.tray.set_tooltip(Some(tip));
    }
}

fn map_menu_id(
    id: &MenuId,
    show_id: &MenuId,
    toggle_id: &MenuId,
    quit_id: &MenuId,
) -> Option<TrayCommand> {
    if id == show_id {
        Some(TrayCommand::ShowWindow)
    } else if id == toggle_id {
        Some(TrayCommand::ToggleEffect)
    } else if id == quit_id {
        Some(TrayCommand::Quit)
    } else {
        None
    }
}

/// Generates a crisp 32x32 RGBA sharp-edged hardware signal-bar icon (emerald when clean, crimson when lagging).
pub fn make_status_rgba(lagging: bool) -> Vec<u8> {
    let w = 32usize;
    let h = 32usize;
    let mut rgba = vec![0u8; w * h * 4];

    let bg = [0u8, 0, 0, 255];
    let border = if lagging {
        [239u8, 68, 68, 255]
    } else {
        [34u8, 197, 94, 255]
    };
    let bar_on = border;
    let bar_off = [48u8, 52, 60, 255];

    for y in 0..h {
        for x in 0..w {
            let idx = (y * w + x) * 4;
            let on_border = x < 2 || x >= w - 2 || y < 2 || y >= h - 2;
            rgba[idx..idx + 4].copy_from_slice(if on_border { &border } else { &bg });
        }
    }

    let bars: [(usize, usize, bool); 4] = [
        (6, 7, true),
        (12, 11, !lagging),
        (18, 15, !lagging),
        (24, 19, !lagging),
    ];
    let baseline = 26usize;
    for (bx, bh, lit) in bars {
        let color = if lit { bar_on } else { bar_off };
        for y in (baseline - bh)..baseline {
            for x in bx..(bx + 3) {
                let idx = (y * w + x) * 4;
                rgba[idx..idx + 4].copy_from_slice(&color);
            }
        }
    }

    rgba
}
