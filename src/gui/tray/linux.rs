//! StatusNotifierItem over the session bus. No GTK event loop is required.
use std::sync::mpsc::{self, Receiver, Sender};

use ksni::{MenuItem, blocking::TrayMethods, menu::StandardItem};

use super::{Action, MenuState, OPEN, QUIT, WakeFn, icon};

pub(super) struct Tray {
    handle: ksni::blocking::Handle<Item>,
    events: Receiver<Action>,
}

impl Tray {
    pub(super) fn new(state: MenuState, wake: WakeFn) -> anyhow::Result<Self> {
        let (send, events) = mpsc::channel();
        let handle = Item { state, send, wake }.spawn()?;
        Ok(Self { handle, events })
    }

    pub(super) fn update(&self, state: MenuState) {
        self.handle.update(|item| item.state = state);
    }

    pub(super) fn next(&self) -> Option<Action> {
        self.events.try_recv().ok()
    }

    pub(super) fn closed(&self) -> bool {
        self.handle.is_closed()
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.handle.shutdown().wait();
    }
}

struct Item {
    state: MenuState,
    send: Sender<Action>,
    wake: WakeFn,
}

impl Item {
    fn entry(label: &str, action: Option<Action>) -> MenuItem<Self> {
        StandardItem {
            label: label.into(),
            enabled: action.is_some(),
            activate: Box::new(move |item: &mut Self| {
                if let Some(action) = action {
                    let _ = item.send.send(action);
                    (item.wake)();
                }
            }),
            ..Default::default()
        }
        .into()
    }
}

impl ksni::Tray for Item {
    fn id(&self) -> String {
        "render-link".into()
    }
    fn title(&self) -> String {
        "Render Link".into()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        let mut image = icon();
        for pixel in image.rgba.as_chunks_mut::<4>().0 {
            pixel.rotate_right(1); // SNI uses ARGB in network byte order.
        }
        vec![ksni::Icon {
            width: image.width as i32,
            height: image.height as i32,
            data: image.rgba,
        }]
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: self.title(),
            description: self.state.status.into(),
            ..Default::default()
        }
    }

    fn activate(&mut self, _: i32, _: i32) {
        let _ = self.send.send(Action::Open);
        (self.wake)();
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        vec![
            Self::entry(self.state.status, None),
            MenuItem::Separator,
            Self::entry(OPEN, Some(Action::Open)),
            Self::entry(
                self.state.toggle(),
                self.state.enabled.map(|on| Action::Set(!on)),
            ),
            Self::entry(
                self.state.scope_toggle(),
                self.state.next_scope().map(Action::SetScope),
            ),
            Self::entry(self.state.sleep_toggle(), Some(Action::ToggleSleep)),
            MenuItem::Separator,
            Self::entry(QUIT, Some(Action::Quit)),
        ]
    }

    fn watcher_offline(&self, _: ksni::OfflineReason) -> bool {
        // Fall back to a normal window instead of leaving an unreachable process.
        (self.wake)();
        false
    }
}
