use std::ops::Range;
use std::rc::Rc;

use gpui_kit::component::alert::Alert;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::form::{Field, Form};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::list::ListItem;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _,
    WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use pgzed_db::{ConnectOptions, Connection};
use pgzed_store::{ConnectionStore, SavedConnection};

const DEFAULT_HOST: &str = "localhost";
const DEFAULT_PORT: &str = "5432";

pub enum ConnectionManagerEvent {
    Connected {
        connection: Connection,
        title: SharedString,
        /// The saved profile the form was showing, if any.
        saved_id: Option<i64>,
    },
}

enum Status {
    Success(SharedString),
    Error(SharedString),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Busy {
    Testing,
    Connecting,
}

struct ConnectionForm {
    name: Entity<InputState>,
    host: Entity<InputState>,
    port: Entity<InputState>,
    user: Entity<InputState>,
    password: Entity<InputState>,
    database: Entity<InputState>,
}

impl ConnectionForm {
    fn new(window: &mut Window, cx: &mut App) -> Self {
        let mut input = |placeholder: &str, masked: bool| {
            let placeholder = SharedString::from(placeholder.to_owned());
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .masked(masked)
            })
        };
        Self {
            name: input("My database", false),
            host: input(DEFAULT_HOST, false),
            port: input(DEFAULT_PORT, false),
            user: input("postgres", false),
            password: input("", true),
            database: input("Optional, defaults to the user name", false),
        }
    }

    fn fill(&self, saved: Option<&SavedConnection>, window: &mut Window, cx: &mut App) {
        let (name, host, port, user, password, database) = match saved {
            Some(saved) => {
                let options = &saved.options;
                (
                    saved.name.clone(),
                    options.host.clone(),
                    options.port.to_string(),
                    options.user.clone(),
                    options.password.clone(),
                    options.database.clone().unwrap_or_default(),
                )
            }
            None => (
                String::new(),
                DEFAULT_HOST.into(),
                DEFAULT_PORT.into(),
                String::new(),
                String::new(),
                String::new(),
            ),
        };
        for (state, value) in [
            (&self.name, name),
            (&self.host, host),
            (&self.port, port),
            (&self.user, user),
            (&self.password, password),
            (&self.database, database),
        ] {
            state.update(cx, |state, cx| state.set_value(value, window, cx));
        }
    }

    fn value(state: &Entity<InputState>, cx: &App) -> SharedString {
        state.read(cx).value()
    }

    fn name(&self, cx: &App) -> Result<String, SharedString> {
        let name = Self::value(&self.name, cx).trim().to_owned();
        if name.is_empty() {
            return Err("Name is required.".into());
        }
        Ok(name)
    }

    fn options(&self, cx: &App) -> Result<ConnectOptions, SharedString> {
        let host = Self::value(&self.host, cx).trim().to_owned();
        if host.is_empty() {
            return Err("Host is required.".into());
        }
        let port = match Self::value(&self.port, cx).trim().parse::<u16>() {
            Ok(port) if port > 0 => port,
            _ => return Err("Port must be a number between 1 and 65535.".into()),
        };
        let user = Self::value(&self.user, cx).trim().to_owned();
        if user.is_empty() {
            return Err("User is required.".into());
        }
        let database = Self::value(&self.database, cx).trim().to_owned();
        Ok(ConnectOptions {
            host,
            port,
            user,
            // Passwords may legitimately start or end with spaces.
            password: Self::value(&self.password, cx).to_string(),
            database: (!database.is_empty()).then_some(database),
        })
    }
}

/// Start screen: saved connections on the left, the selected (or new)
/// connection's form on the right.
pub struct ConnectionManager {
    store: Rc<ConnectionStore>,
    connections: Vec<SavedConnection>,
    /// The saved connection shown in the form; `None` while drafting a new one.
    editing: Option<i64>,
    form: ConnectionForm,
    status: Option<Status>,
    busy: Option<Busy>,
    /// Pending test or connect; replacing or clearing it cancels the attempt.
    task: Option<Task<()>>,
}

impl EventEmitter<ConnectionManagerEvent> for ConnectionManager {}

impl ConnectionManager {
    pub fn new(store: Rc<ConnectionStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let form = ConnectionForm::new(window, cx);
        form.fill(None, window, cx);
        let mut this = Self {
            store,
            connections: Vec::new(),
            editing: None,
            form,
            status: None,
            busy: None,
            task: None,
        };
        this.reload();
        if let Some(first) = this.connections.first().cloned() {
            this.show(Some(first), window, cx);
        }
        this
    }

    fn reload(&mut self) {
        match self.store.list() {
            Ok(connections) => self.connections = connections,
            Err(err) => self.status = Some(Status::Error(format!("{err:#}").into())),
        }
    }

    fn show(
        &mut self,
        saved: Option<SavedConnection>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editing = saved.as_ref().map(|saved| saved.id);
        self.form.fill(saved.as_ref(), window, cx);
        self.status = None;
        self.busy = None;
        self.task = None;
        cx.notify();
    }

    fn new_connection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show(None, window, cx);
        self.form.name.focus_handle(cx).focus(window, cx);
    }

    fn select(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let saved = self.connections[ix].clone();
        if self.editing != Some(saved.id) {
            self.show(Some(saved), window, cx);
        }
    }

    fn fail(&mut self, message: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.status = Some(Status::Error(message.into()));
        cx.notify();
    }

    fn save(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let (name, options) = match self
            .form
            .name(cx)
            .and_then(|name| Ok((name, self.form.options(cx)?)))
        {
            Ok(fields) => fields,
            Err(message) => return self.fail(message, cx),
        };
        let saved = match self.editing {
            Some(id) => {
                let saved = SavedConnection { id, name, options };
                self.store.update(&saved).map(|()| saved)
            }
            None => self.store.insert(&name, &options),
        };
        match saved {
            Ok(saved) => {
                self.editing = Some(saved.id);
                self.reload();
                self.status = Some(Status::Success(format!("Saved “{}”.", saved.name).into()));
                cx.notify();
            }
            Err(err) => self.fail(format!("Could not save: {err:#}"), cx),
        }
    }

    fn confirm_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(saved) = self
            .editing
            .and_then(|id| self.connections.iter().find(|c| c.id == id))
        else {
            return;
        };
        let (id, name) = (saved.id, saved.name.clone());
        let this = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let this = this.clone();
            alert
                .title(format!("Delete “{name}”?"))
                .description("The saved connection is removed. This cannot be undone.")
                .ok_text("Delete")
                .show_cancel(true)
                .on_ok(move |_, window, cx| {
                    this.update(cx, |this, cx| this.delete(id, window, cx)).ok();
                    true
                })
        });
    }

    fn delete(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(err) = self.store.delete(id) {
            return self.fail(format!("Could not delete: {err:#}"), cx);
        }
        self.reload();
        let next = self.connections.first().cloned();
        self.show(next, window, cx);
    }

    fn test(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let options = match self.form.options(cx) {
            Ok(options) => options,
            Err(message) => return self.fail(message, cx),
        };
        self.start(Busy::Testing, cx);
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = Connection::connect(&options).await;
            this.update(cx, |this, cx| {
                this.busy = None;
                this.status = Some(match result {
                    Ok(_) => Status::Success(
                        format!(
                            "Connected to {}:{} as {}.",
                            options.host, options.port, options.user
                        )
                        .into(),
                    ),
                    Err(err) => Status::Error(format!("{err:#}").into()),
                });
                cx.notify();
            })
            .ok();
        }));
    }

    fn connect(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let options = match self.form.options(cx) {
            Ok(options) => options,
            Err(message) => return self.fail(message, cx),
        };
        let title: SharedString = match self.form.name(cx) {
            Ok(name) => name.into(),
            Err(_) => format!("{}@{}", options.user, options.host).into(),
        };
        let saved_id = self.editing;
        self.start(Busy::Connecting, cx);
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = Connection::connect(&options).await;
            this.update(cx, |this, cx| {
                this.busy = None;
                match result {
                    Ok(connection) => {
                        this.status = None;
                        cx.emit(ConnectionManagerEvent::Connected {
                            connection,
                            title,
                            saved_id,
                        });
                    }
                    Err(err) => this.status = Some(Status::Error(format!("{err:#}").into())),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn start(&mut self, busy: Busy, cx: &mut Context<Self>) {
        self.busy = Some(busy);
        self.status = None;
        cx.notify();
    }

    fn render_items(
        &mut self,
        range: Range<usize>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<ListItem> {
        let muted = cx.theme().muted_foreground;
        range
            .map(|ix| {
                let saved = &self.connections[ix];
                let options = &saved.options;
                let mut target = format!("{}@{}:{}", options.user, options.host, options.port);
                if let Some(database) = &options.database {
                    target.push('/');
                    target.push_str(database);
                }
                ListItem::new(ix)
                    .selected(self.editing == Some(saved.id))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(Icon::new(IconName::HardDrive).small())
                            .child(
                                v_flex()
                                    .min_w_0()
                                    .child(div().truncate().child(saved.name.clone()))
                                    .child(
                                        div().truncate().text_xs().text_color(muted).child(target),
                                    ),
                            ),
                    )
                    .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                        this.select(ix, window, cx);
                        if event.click_count() == 2 {
                            this.connect(window, cx);
                        }
                    }))
            })
            .collect()
    }

    fn render_sidebar(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let list = if self.connections.is_empty() {
            div()
                .p_3()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("No saved connections yet.")
                .into_any_element()
        } else {
            uniform_list(
                "connections",
                self.connections.len(),
                cx.processor(Self::render_items),
            )
            .flex_1()
            .px_1()
            .into_any_element()
        };
        v_flex()
            .w(px(280.))
            .h_full()
            .flex_none()
            .bg(theme.sidebar)
            .border_r_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .justify_between()
                    .px_3()
                    .py_2()
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("CONNECTIONS"),
                    )
                    .child(
                        Button::new("new-connection")
                            .ghost()
                            .small()
                            .icon(IconName::Plus)
                            .tooltip("New connection")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.new_connection(window, cx)),
                            ),
                    ),
            )
            .child(list)
    }

    fn render_form(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.busy;
        let form = &self.form;
        let status = self.status.as_ref().map(|status| match status {
            Status::Success(message) => Alert::success("status", message.clone()),
            Status::Error(message) => Alert::error("status", message.clone()),
        });

        v_flex()
            .w(px(520.))
            .gap_4()
            .child(
                div()
                    .text_lg()
                    .font_semibold()
                    .child(if self.editing.is_some() {
                        "Edit Connection"
                    } else {
                        "New Connection"
                    }),
            )
            .child(
                Form::horizontal()
                    .label_width(px(90.))
                    .child(
                        Field::new()
                            .label("Name")
                            .required(true)
                            .child(Input::new(&form.name)),
                    )
                    .child(
                        Field::new()
                            .label("Host")
                            .required(true)
                            .child(Input::new(&form.host)),
                    )
                    .child(
                        Field::new()
                            .label("Port")
                            .required(true)
                            .child(Input::new(&form.port)),
                    )
                    .child(
                        Field::new()
                            .label("User")
                            .required(true)
                            .child(Input::new(&form.user)),
                    )
                    .child(
                        Field::new()
                            .label("Password")
                            .child(Input::new(&form.password).mask_toggle()),
                    )
                    .child(
                        Field::new()
                            .label("Database")
                            .child(Input::new(&form.database)),
                    ),
            )
            .children(status)
            .child(
                h_flex()
                    .gap_2()
                    .when(self.editing.is_some(), |this| {
                        this.child(
                            Button::new("delete")
                                .danger()
                                .outline()
                                .icon(IconName::Delete)
                                .label("Delete")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.confirm_delete(window, cx)
                                })),
                        )
                    })
                    .child(div().flex_1())
                    .child(
                        Button::new("test")
                            .outline()
                            .label("Test Connection")
                            .loading(busy == Some(Busy::Testing))
                            .disabled(busy.is_some())
                            .on_click(cx.listener(|this, _, window, cx| this.test(window, cx))),
                    )
                    .child(
                        Button::new("save")
                            .outline()
                            .label("Save")
                            .disabled(busy.is_some())
                            .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
                    )
                    .child(
                        Button::new("connect")
                            .primary()
                            .label("Connect")
                            .loading(busy == Some(Busy::Connecting))
                            .disabled(busy.is_some())
                            .on_click(cx.listener(|this, _, window, cx| this.connect(window, cx))),
                    ),
            )
    }
}

impl Render for ConnectionManager {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        h_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .text_sm()
            .child(self.render_sidebar(cx))
            .child(
                div()
                    .id("connection-form")
                    .flex_1()
                    .h_full()
                    .overflow_y_scroll()
                    .flex()
                    .justify_center()
                    .pt_16()
                    .child(self.render_form(cx)),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use gpui_kit::component::Root;
    use gpui_kit::{TestAppContext, VisualTestContext};

    use super::*;
    // `gpui_kit::*` (reached through `super::*`) exports GPUI's `test`
    // attribute; the plain `#[test]` it expands to must stay the built-in one.
    use std::prelude::v1::test;

    fn open(cx: &mut TestAppContext) -> (Entity<ConnectionManager>, &mut VisualTestContext) {
        cx.update(gpui_kit::init);
        cx.executor().allow_parking();
        let mut manager = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let store = Rc::new(ConnectionStore::open_in_memory().unwrap());
            let view = cx.new(|cx| ConnectionManager::new(store, window, cx));
            manager = Some(view.clone());
            Root::new(view, window, cx)
        });
        (manager.unwrap(), cx)
    }

    fn fill(manager: &Entity<ConnectionManager>, fields: [&str; 6], cx: &mut VisualTestContext) {
        manager.update_in(cx, |this, window, cx| {
            let form = &this.form;
            let states = [
                &form.name,
                &form.host,
                &form.port,
                &form.user,
                &form.password,
                &form.database,
            ];
            for (state, value) in states.into_iter().zip(fields) {
                state.update(cx, |state, cx| {
                    state.set_value(value.to_owned(), window, cx)
                });
            }
        });
    }

    fn error(manager: &Entity<ConnectionManager>, cx: &mut VisualTestContext) -> Option<String> {
        manager.read_with(cx, |this, _| match &this.status {
            Some(Status::Error(message)) => Some(message.to_string()),
            _ => None,
        })
    }

    /// The connect attempt runs on the database runtime, outside the test
    /// scheduler, so poll until its result lands back on the view.
    fn wait_until_idle(manager: &Entity<ConnectionManager>, cx: &mut VisualTestContext) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while manager.read_with(cx, |this, _| this.busy.is_some()) {
            assert!(
                Instant::now() < deadline,
                "connection attempt never finished"
            );
            std::thread::sleep(Duration::from_millis(10));
            cx.run_until_parked();
        }
    }

    #[gpui_kit::test]
    fn failed_test_connection_reports_the_driver_error(cx: &mut TestAppContext) {
        let (manager, cx) = open(cx);
        // Port 1 on loopback is closed, so the server refuses immediately.
        fill(&manager, ["Broken", "127.0.0.1", "1", "alice", "", ""], cx);
        manager.update_in(cx, |this, window, cx| this.test(window, cx));
        wait_until_idle(&manager, cx);
        let message = error(&manager, cx).expect("test must report a failure");
        assert!(message.contains("error connecting to server"), "{message}");
    }

    #[gpui_kit::test]
    fn invalid_fields_are_rejected_before_connecting(cx: &mut TestAppContext) {
        let (manager, cx) = open(cx);
        fill(&manager, ["x", "localhost", "65536", "alice", "", ""], cx);
        manager.update_in(cx, |this, window, cx| this.test(window, cx));
        assert_eq!(
            error(&manager, cx).as_deref(),
            Some("Port must be a number between 1 and 65535.")
        );
        assert!(manager.read_with(cx, |this, _| this.busy.is_none()));
    }

    #[gpui_kit::test]
    fn save_edit_and_delete_round_trip(cx: &mut TestAppContext) {
        let (manager, cx) = open(cx);
        fill(
            &manager,
            ["prod", "db.internal", "6543", "alice", "secret", ""],
            cx,
        );
        manager.update_in(cx, |this, window, cx| this.save(window, cx));
        let saved = manager.read_with(cx, |this, _| {
            assert_eq!(this.connections.len(), 1);
            assert_eq!(this.editing, Some(this.connections[0].id));
            this.connections[0].clone()
        });
        assert_eq!(
            saved.options,
            ConnectOptions {
                host: "db.internal".into(),
                port: 6543,
                user: "alice".into(),
                password: "secret".into(),
                database: None,
            }
        );

        // Saving again while editing updates in place instead of duplicating.
        fill(
            &manager,
            ["prod-eu", "db.internal", "6543", "alice", "secret", "app"],
            cx,
        );
        manager.update_in(cx, |this, window, cx| this.save(window, cx));
        manager.read_with(cx, |this, _| {
            assert_eq!(this.connections.len(), 1);
            assert_eq!(this.connections[0].name, "prod-eu");
            assert_eq!(this.connections[0].options.database.as_deref(), Some("app"));
        });

        manager.update_in(cx, |this, window, cx| this.delete(saved.id, window, cx));
        manager.read_with(cx, |this, cx| {
            assert!(this.connections.is_empty());
            assert_eq!(this.editing, None);
            assert_eq!(this.form.name.read(cx).value().as_ref(), "");
        });
    }
}
