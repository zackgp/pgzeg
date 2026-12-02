use std::rc::Rc;

use gpui_kit::component::alert::Alert;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, StyledExt as _,
    WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use pgzed_db::{ColumnInfo, Connection, TableRef};

/// What the editor needs to know about the opened table.
pub struct TableMeta {
    pub primary_key: Vec<String>,
    pub columns: Vec<ColumnInfo>,
}

pub enum RowEditorEvent {
    /// `row` of the current page now holds `values`, as the server stored them.
    Saved {
        row: usize,
        values: Vec<Option<SharedString>>,
    },
}

enum Status {
    Success(SharedString),
    Error(SharedString),
}

struct Field {
    input: Entity<TextareaState>,
    /// The value as loaded or last saved; `None` is SQL NULL.
    original: Option<SharedString>,
    is_null: bool,
}

impl Field {
    /// The value the field would save; `None` is SQL NULL.
    fn current(&self, cx: &App) -> Option<SharedString> {
        (!self.is_null).then(|| self.input.read(cx).value())
    }

    fn is_changed(&self, cx: &App) -> bool {
        self.current(cx) != self.original
    }

    fn show(&mut self, value: Option<SharedString>, window: &mut Window, cx: &mut App) {
        self.is_null = value.is_none();
        let placeholder = if self.is_null { "NULL" } else { "" };
        self.input.update(cx, |input, cx| {
            input.set_value(value.clone().unwrap_or_default(), window, cx);
            input.set_placeholder(placeholder, window, cx);
        });
        self.original = value;
    }
}

/// Side panel showing the selected grid row as editable fields.
pub struct RowEditor {
    connection: Connection,
    table: Option<(TableRef, Rc<TableMeta>)>,
    /// Column indices of the primary key; empty when rows can't be addressed,
    /// which makes the editor read-only.
    key: Vec<usize>,
    fields: Vec<Field>,
    /// The page row shown, if any.
    row: Option<usize>,
    status: Option<Status>,
    saving: bool,
    save_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<RowEditorEvent> for RowEditor {}

impl RowEditor {
    pub fn new(connection: Connection) -> Self {
        Self {
            connection,
            table: None,
            key: Vec::new(),
            fields: Vec::new(),
            row: None,
            status: None,
            saving: false,
            save_task: None,
            _subscriptions: Vec::new(),
        }
    }

    pub fn row(&self) -> Option<usize> {
        self.row
    }

    pub fn is_dirty(&self, cx: &App) -> bool {
        self.row.is_some() && self.fields.iter().any(|field| field.is_changed(cx))
    }

    /// Prepares one field per column of `table`; no row is shown until
    /// [`Self::show_row`].
    pub fn set_table(
        &mut self,
        table: TableRef,
        meta: Rc<TableMeta>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key: Option<Vec<usize>> = meta
            .primary_key
            .iter()
            .map(|name| meta.columns.iter().position(|c| &c.name == name))
            .collect();
        self.key = key.unwrap_or_default();
        self.fields.clear();
        self._subscriptions.clear();
        for ix in 0..meta.columns.len() {
            let input = cx.new(|cx| TextareaState::new(window, cx).auto_grow(1, 8));
            self._subscriptions.push(cx.subscribe_in(
                &input,
                window,
                move |this, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.field_edited(ix, window, cx);
                    }
                },
            ));
            self.fields.push(Field {
                input,
                original: None,
                is_null: false,
            });
        }
        self.table = Some((table, meta));
        self.clear(cx);
    }

    /// Forgets the table, e.g. while another one loads.
    pub fn clear_table(&mut self, cx: &mut Context<Self>) {
        self.table = None;
        self.key.clear();
        self.fields.clear();
        self._subscriptions.clear();
        self.clear(cx);
    }

    /// Shows no row.
    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.row = None;
        self.status = None;
        self.saving = false;
        self.save_task = None;
        cx.notify();
    }

    pub fn show_row(
        &mut self,
        row: usize,
        values: &[Option<SharedString>],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear(cx);
        if values.len() != self.fields.len() {
            self.status = Some(Status::Error(
                "The table's columns changed since it was opened; reopen it to edit.".into(),
            ));
            return;
        }
        for (field, value) in self.fields.iter_mut().zip(values) {
            field.show(value.clone(), window, cx);
        }
        self.row = Some(row);
    }

    fn field_edited(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let field = &mut self.fields[ix];
        // Typing into a NULL field turns it into a string.
        if field.is_null && !field.input.read(cx).value().is_empty() {
            field.is_null = false;
            field
                .input
                .update(cx, |input, cx| input.set_placeholder("", window, cx));
        }
        cx.notify();
    }

    fn toggle_null(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let field = &mut self.fields[ix];
        field.is_null = !field.is_null;
        let placeholder = if field.is_null { "NULL" } else { "" };
        field.input.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.set_placeholder(placeholder, window, cx);
        });
        cx.notify();
    }

    fn changed_columns(&self, cx: &App) -> Vec<usize> {
        (0..self.fields.len())
            .filter(|&ix| self.fields[ix].is_changed(cx))
            .collect()
    }

    fn confirm_save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((table, meta)) = &self.table else {
            return;
        };
        let changed: Vec<&str> = self
            .changed_columns(cx)
            .into_iter()
            .map(|ix| meta.columns[ix].name.as_str())
            .collect();
        let description = format!(
            "Update {} in this row of {}?",
            changed.join(", "),
            table.qualified_name()
        );
        let this = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let this = this.clone();
            alert
                .title("Save changes?")
                .description(description.clone())
                .ok_text("Save")
                .show_cancel(true)
                .on_ok(move |_, window, cx| {
                    this.update(cx, |this, cx| this.save(window, cx)).ok();
                    true
                })
        });
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(row), Some((table, meta))) = (self.row, self.table.clone()) else {
            return;
        };
        let key: Option<Vec<(usize, String)>> = self
            .key
            .iter()
            .map(|&ix| Some((ix, self.fields[ix].original.as_ref()?.to_string())))
            .collect();
        let Some(key) = key.filter(|key| !key.is_empty()) else {
            return;
        };
        let changes: Vec<(usize, Option<String>)> = self
            .changed_columns(cx)
            .into_iter()
            .map(|ix| (ix, self.fields[ix].current(cx).map(|v| v.to_string())))
            .collect();
        if changes.is_empty() {
            return;
        }
        self.saving = true;
        self.status = None;
        let connection = self.connection.clone();
        self.save_task =
            Some(cx.spawn_in(window, async move |this, cx| {
                let result = connection
                    .update_row(&table, &meta.columns, &key, &changes)
                    .await;
                this.update_in(cx, |this, window, cx| {
                    this.saving = false;
                    match result {
                        Ok(Some(values)) => {
                            let values: Vec<Option<SharedString>> =
                                values.into_iter().map(|v| v.map(Into::into)).collect();
                            for (field, value) in this.fields.iter_mut().zip(&values) {
                                field.show(value.clone(), window, cx);
                            }
                            this.status = Some(Status::Success("Saved.".into()));
                            cx.emit(RowEditorEvent::Saved { row, values });
                        }
                        Ok(None) => this.status = Some(Status::Error(
                            "No row matched: it was deleted or its key changed. Reload the page."
                                .into(),
                        )),
                        Err(err) => this.status = Some(Status::Error(format!("{err:#}").into())),
                    }
                    cx.notify();
                })
                .ok();
            }));
        cx.notify();
    }

    fn confirm_discard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let this = this.clone();
            alert
                .title("Discard changes?")
                .description("The edited values are reverted to the row as loaded.")
                .ok_text("Discard")
                .show_cancel(true)
                .on_ok(move |_, window, cx| {
                    this.update(cx, |this, cx| this.discard(window, cx)).ok();
                    true
                })
        });
    }

    fn discard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for field in &mut self.fields {
            field.show(field.original.clone(), window, cx);
        }
        self.status = None;
        cx.notify();
    }

    fn render_fields(&self, read_only: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let Some((_, meta)) = &self.table else {
            return v_flex();
        };
        let theme = cx.theme();
        v_flex()
            .gap_3()
            .children(meta.columns.iter().zip(&self.fields).enumerate().map(
                |(ix, (column, field))| {
                    let changed = field.is_changed(cx);
                    v_flex()
                        .gap_1()
                        .child(
                            h_flex()
                                .gap_2()
                                .child(
                                    div()
                                        .font_medium()
                                        .when(changed, |name| name.text_color(theme.primary))
                                        .child(column.name.clone()),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .truncate()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(column.data_type.clone()),
                                )
                                .child(
                                    Button::new(("null", ix))
                                        .ghost()
                                        .xsmall()
                                        .label("NULL")
                                        .tooltip("Toggle NULL")
                                        .selected(field.is_null)
                                        .disabled(read_only)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.toggle_null(ix, window, cx)
                                        })),
                                ),
                        )
                        .child(Textarea::new(&field.input).disabled(read_only))
                },
            ))
    }
}

impl Render for RowEditor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let header = h_flex()
            .h_9()
            .px_3()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .child(div().font_medium().child("Row"))
            .when_some(self.row, |header, row| {
                header.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(format!("#{}", row + 1)),
                )
            });
        let panel = v_flex()
            .size_full()
            .bg(theme.background)
            .text_sm()
            .child(header);
        if self.row.is_none() {
            return panel
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .p_4()
                        .text_color(theme.muted_foreground)
                        .child("Select a row to edit its values."),
                )
                .children(self.status.as_ref().map(render_status));
        }

        let read_only = self.key.is_empty();
        let dirty = self.is_dirty(cx);
        let saving = self.saving;
        panel
            .when(read_only, |panel| {
                panel.child(div().p_3().child(Alert::info(
                    "read-only",
                    "This table has no primary key, so its rows can't be edited.",
                )))
            })
            .child(
                div()
                    .id("row-fields")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p_3()
                    .child(self.render_fields(read_only, cx)),
            )
            .children(
                self.status
                    .as_ref()
                    .map(|status| div().px_3().child(render_status(status))),
            )
            .child(
                h_flex()
                    .p_3()
                    .gap_2()
                    .justify_end()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(
                        Button::new("discard")
                            .outline()
                            .label("Discard")
                            .disabled(!dirty || saving)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.confirm_discard(window, cx)),
                            ),
                    )
                    .child(
                        Button::new("save")
                            .primary()
                            .label("Save")
                            .loading(saving)
                            .disabled(!dirty || saving || read_only)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.confirm_save(window, cx)),
                            ),
                    ),
            )
    }
}

fn render_status(status: &Status) -> Alert {
    match status {
        Status::Success(message) => Alert::success("row-status", message.clone()),
        Status::Error(message) => Alert::error("row-status", message.clone()),
    }
}
