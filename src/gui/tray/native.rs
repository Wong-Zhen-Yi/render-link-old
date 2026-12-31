//! Native Windows notification-area and macOS menu-bar integration.
use std::sync::{
    Arc,
    mpsc::{self, Receiver},
};

use tray_icon::{
    Icon, MouseButton, TrayIcon, TrayIconBuilder, TrayIconEvent,
    menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
};

use super::{Action, MenuState, OPEN, QUIT, WakeFn, icon};

enum NativeEvent {
    Open,
    Menu(MenuEvent),
}

pub(super) struct Tray {
    icon: TrayIcon,
    events: Receiver<NativeEvent>,
    status: MenuItem,
    open: MenuItem,
    toggle: MenuItem,
    scope: MenuItem,
    sleep: MenuItem,
    quit: MenuItem,
    state: MenuState,
}

impl Tray {
    pub(super) fn new(state: MenuState, wake: WakeFn) -> anyhow::Result<Self> {
        let (tx, events) = mpsc::channel();
        let tray_tx = tx.clone();
        let tray_wake = Arc::clone(&wake);
        TrayIconEvent::set_event_handler(Some(move |event| {
            if matches!(
                event,
                TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                }
            ) {
                let _ = tray_tx.send(NativeEvent::Open);
                tray_wake();
            }
        }));
        MenuEvent::set_event_handler(Some(Arc::new(move |event| {
            let _ = tx.send(NativeEvent::Menu(event));
            wake();
        })));
        let status = MenuItem::new(state.status, false, None);
        let open = MenuItem::new(OPEN, true, None);
        let toggle = MenuItem::new(state.toggle(), state.enabled.is_some(), None);
        let scope = MenuItem::new(state.scope_toggle(), state.job_scope.is_some(), None);
        let sleep = MenuItem::new(state.sleep_toggle(), true, None);
        let quit = MenuItem::new(QUIT, true, None);
        let menu = Menu::new();
        menu.append_items(&[
            &status,
            &PredefinedMenuItem::separator(),
            &open,
            &toggle,
            &scope,
            &sleep,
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
            events,
            status,
            open,
            toggle,
            scope,
            sleep,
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
        self.sleep.set_text(state.sleep_toggle());
        let _ = self
            .icon
            .set_tooltip(Some(format!("Render Link · {}", state.status)));
    }

    pub(super) fn next(&self) -> Option<Action> {
        while let Ok(event) = self.events.try_recv() {
            match event {
                NativeEvent::Open => return Some(Action::Open),
                NativeEvent::Menu(event) => {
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
                    if event.id() == self.sleep.id() {
                        return Some(Action::ToggleSleep);
                    }
                }
            }
        }
        None
    }

    pub(super) fn closed(&self) -> bool {
        false
    }
}
