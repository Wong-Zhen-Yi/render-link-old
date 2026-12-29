//! Native Windows notification-area and macOS menu-bar integration.
use tray_icon::{
    Icon, MouseButton, TrayIcon, TrayIconBuilder, TrayIconEvent,
    menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
};

use super::{Action, MenuState, OPEN, QUIT, icon};

pub(super) struct Tray {
    icon: TrayIcon,
    status: MenuItem,
    open: MenuItem,
    toggle: MenuItem,
    scope: MenuItem,
    quit: MenuItem,
    state: MenuState,
}

impl Tray {
    pub(super) fn new(state: MenuState) -> anyhow::Result<Self> {
        let status = MenuItem::new(state.status, false, None);
        let open = MenuItem::new(OPEN, true, None);
        let toggle = MenuItem::new(state.toggle(), state.enabled.is_some(), None);
        let scope = MenuItem::new(state.scope_toggle(), state.job_scope.is_some(), None);
        let quit = MenuItem::new(QUIT, true, None);
        let menu = Menu::new();
        menu.append_items(&[
            &status,
            &PredefinedMenuItem::separator(),
            &open,
            &toggle,
            &scope,
            &PredefinedMenuItem::separator(),
            &quit,
        ])?;
        let image = icon();
        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(!cfg!(windows))
            .with_tooltip(format!("Render Link · {}", state.status))
            .with_icon(Icon::from_rgba(image.rgba, image.width, image.height)?)
            .build()?;
        Ok(Self {
            icon,
            status,
            open,
            toggle,
            scope,
            quit,
            state,
        })
    }

    pub(super) fn update(&mut self, state: MenuState) {
        self.state = state;
        self.status.set_text(state.status);
        self.toggle.set_text(state.toggle());
        self.toggle.set_enabled(state.enabled.is_some());
        self.scope.set_text(state.scope_toggle());
        self.scope.set_enabled(state.job_scope.is_some());
        let _ = self
            .icon
            .set_tooltip(Some(format!("Render Link · {}", state.status)));
    }

    pub(super) fn next(&self) -> Option<Action> {
        while let Ok(event) = TrayIconEvent::receiver().try_recv() {
            if matches!(
                event,
                TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                }
            ) {
                return Some(Action::Open);
            }
        }
        while let Ok(event) = MenuEvent::receiver().try_recv() {
            if event.id() == self.open.id() {
                return Some(Action::Open);
            }
            if event.id() == self.quit.id() {
                return Some(Action::Quit);
            }
            if event.id() == self.toggle.id() {
                return self.state.enabled.map(|on| Action::Set(!on));
            }
            if event.id() == self.scope.id() {
                return self.state.next_scope().map(Action::SetScope);
            }
        }
        None
    }

    pub(super) fn closed(&self) -> bool {
        false
    }
}
