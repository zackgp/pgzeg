use std::rc::Rc;

use gpui_kit::*;
use pgzed_store::ConnectionStore;

use crate::connection_manager::{ConnectionManager, ConnectionManagerEvent};
use crate::workspace::{Workspace, WorkspaceEvent};

pub const APP_TITLE: &str = "pgzed";

/// Window content: the connection manager until a connection is opened,
/// then that connection's workspace.
pub struct AppView {
    store: Rc<ConnectionStore>,
    manager: Entity<ConnectionManager>,
    /// The open session; dropping it (and its connection) disconnects.
    workspace: Option<(Entity<Workspace>, Subscription)>,
    _manager_subscription: Subscription,
}

impl AppView {
    pub fn new(store: ConnectionStore, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = Rc::new(store);
        let manager = cx.new(|cx| ConnectionManager::new(store.clone(), window, cx));
        let subscription = cx.subscribe_in(&manager, window, Self::on_manager_event);
        Self {
            store,
            manager,
            workspace: None,
            _manager_subscription: subscription,
        }
    }

    fn on_manager_event(
        &mut self,
        _: &Entity<ConnectionManager>,
        event: &ConnectionManagerEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ConnectionManagerEvent::Connected {
            connection,
            title,
            saved_id,
        } = event;
        window.set_window_title(&format!("{title} — {APP_TITLE}"));
        let (connection, title, store) = (connection.clone(), title.clone(), self.store.clone());
        let workspace =
            cx.new(|cx| Workspace::new(connection, title, store, *saved_id, window, cx));
        let subscription = cx.subscribe_in(&workspace, window, |this, _, event, window, cx| {
            let WorkspaceEvent::Disconnect = event;
            this.workspace = None;
            window.set_window_title(APP_TITLE);
            cx.notify();
        });
        self.workspace = Some((workspace, subscription));
        cx.notify();
    }
}

impl Render for AppView {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        match &self.workspace {
            Some((workspace, _)) => workspace.clone().into_any_element(),
            None => self.manager.clone().into_any_element(),
        }
    }
}
