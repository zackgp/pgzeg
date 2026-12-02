use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::list::ListItem;
use gpui_kit::component::pagination::Pagination;
use gpui_kit::component::resizable::{h_resizable, resizable_panel};
use gpui_kit::component::searchable_list::SearchableVec;
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::table::{DataTable, TableEvent, TableState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, WindowExt as _, h_flex,
    v_flex,
};
use gpui_kit::*;
use pgzed_db::{Connection, TableRef};
use pgzed_store::ConnectionStore;

use crate::data_grid::ResultGrid;
use crate::row_editor::{RowEditor, RowEditorEvent, TableMeta};

/// Rows per page in the grid.
const PAGE_SIZE: u64 = 100;

type SchemaSelect = SelectState<SearchableVec<SharedString>>;

/// Work deferred until unsaved row edits are confirmed discarded.
type Then = Box<dyn FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>)>;

pub enum WorkspaceEvent {
    Disconnect,
}

/// The table shown in the grid and where its pager stands.
struct OpenedTable {
    table: TableRef,
    /// Primary key (the page order) and columns; `None` until the first page
    /// has loaded.
    meta: Option<Rc<TableMeta>>,
    /// Zero-based.
    page: u64,
    total_rows: Option<u64>,
    loading: bool,
}

impl OpenedTable {
    fn total_pages(&self) -> Option<u64> {
        Some(self.total_rows?.div_ceil(PAGE_SIZE).max(1))
    }
}

/// Main window: schema picker, table filter and table list on the left,
/// result grid on the right, status bar at the bottom.
pub struct Workspace {
    connection: Connection,
    title: SharedString,
    store: Rc<ConnectionStore>,
    /// The saved profile this session was opened from; the selected schema
    /// is remembered for it. `None` for an unsaved form.
    saved_id: Option<i64>,
    schema_select: Entity<SchemaSelect>,
    schema: Option<SharedString>,
    filter: Entity<InputState>,
    /// Tables of `schema`.
    tables: Vec<TableRef>,
    /// Indices into `tables` whose names match `filter`.
    visible: Vec<usize>,
    selected_table: Option<usize>,
    opened: Option<OpenedTable>,
    grid: Entity<TableState<ResultGrid>>,
    editor: Entity<RowEditor>,
    show_editor: bool,
    status: SharedString,
    /// In-flight schema or table-list load; replacing it cancels the previous
    /// one so a slow response never overwrites a newer schema choice.
    tables_task: Option<Task<()>>,
    /// In-flight page load, likewise.
    rows_task: Option<Task<()>>,
    /// In-flight row count of the opened table, likewise.
    count_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<WorkspaceEvent> for Workspace {}

impl Workspace {
    pub fn new(
        connection: Connection,
        title: SharedString,
        store: Rc<ConnectionStore>,
        saved_id: Option<i64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let grid = cx.new(|cx| TableState::new(ResultGrid::default(), window, cx));
        let editor = cx.new(|_| RowEditor::new(connection.clone()));
        let schema_select = cx.new(|cx| {
            SchemaSelect::new(SearchableVec::new(Vec::new()), None, window, cx).searchable(true)
        });
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter tables"));
        let subscriptions = vec![
            cx.subscribe(&schema_select, |this, _, event: &SelectEvent<_>, cx| {
                if let SelectEvent::Confirm(Some(schema)) = event {
                    this.choose_schema(schema.clone(), cx);
                }
            }),
            cx.subscribe(&filter, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.apply_filter(cx);
                }
            }),
            cx.subscribe_in(&grid, window, |this, _, event: &TableEvent, window, cx| {
                if let TableEvent::SelectRow(ix) = event {
                    this.select_row(*ix, window, cx);
                }
            }),
            cx.subscribe(&editor, |this, _, event: &RowEditorEvent, cx| {
                let RowEditorEvent::Saved { row, values } = event;
                this.grid.update(cx, |state, cx| {
                    state.delegate_mut().set_row(*row, values.clone());
                    cx.notify();
                });
                this.status = "Row saved.".into();
                cx.notify();
            }),
        ];

        let mut this = Self {
            connection,
            title,
            store,
            saved_id,
            schema_select,
            schema: None,
            filter,
            tables: Vec::new(),
            visible: Vec::new(),
            selected_table: None,
            opened: None,
            grid,
            editor,
            show_editor: true,
            status: "Loading schemas…".into(),
            tables_task: None,
            rows_task: None,
            count_task: None,
            _subscriptions: subscriptions,
        };
        this.load_schemas(window, cx);
        this
    }

    fn load_schemas(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let remembered = match self.saved_id.map(|id| self.store.last_schema(id)) {
            Some(Ok(schema)) => schema,
            Some(Err(err)) => {
                self.status = format!("Could not read the last schema: {err:#}").into();
                None
            }
            None => None,
        };
        let connection = self.connection.clone();
        self.tables_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = connection.schemas().await;
            this.update_in(cx, |this, window, cx| {
                let schemas: Vec<SharedString> = match result {
                    Ok(schemas) => schemas.into_iter().map(Into::into).collect(),
                    Err(err) => {
                        this.status = format!("Loading schemas failed: {err:#}").into();
                        return cx.notify();
                    }
                };
                let initial = remembered
                    .and_then(|name| schemas.iter().find(|s| s.as_ref() == name).cloned())
                    .or_else(|| schemas.first().cloned());
                this.schema_select.update(cx, |select, cx| {
                    select.set_items(SearchableVec::new(schemas), window, cx);
                    if let Some(initial) = &initial {
                        select.set_selected_value(initial, window, cx);
                    }
                });
                match initial {
                    Some(schema) => this.open_schema(schema, cx),
                    None => {
                        this.status = "No schemas available to this user.".into();
                        cx.notify();
                    }
                }
            })
            .ok();
        }));
    }

    /// A schema picked by the user: open it and remember it for this profile.
    fn choose_schema(&mut self, schema: SharedString, cx: &mut Context<Self>) {
        if self.schema.as_ref() == Some(&schema) {
            return;
        }
        self.open_schema(schema.clone(), cx);
        if let Some(id) = self.saved_id
            && let Err(err) = self.store.set_last_schema(id, &schema)
        {
            self.status = format!("Could not remember the schema: {err:#}").into();
        }
    }

    fn open_schema(&mut self, schema: SharedString, cx: &mut Context<Self>) {
        self.schema = Some(schema.clone());
        self.tables.clear();
        self.visible.clear();
        self.selected_table = None;
        self.status = format!("Loading tables in {schema}…").into();
        let connection = self.connection.clone();
        self.tables_task = Some(cx.spawn(async move |this, cx| {
            let result = connection.tables(&schema).await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(tables) => {
                        this.status = format!("{} tables in {schema}", tables.len()).into();
                        this.tables = tables;
                        this.apply_filter(cx);
                    }
                    Err(err) => this.status = format!("Loading tables failed: {err:#}").into(),
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Case-insensitive substring match on table names; an empty filter shows
    /// every table.
    fn apply_filter(&mut self, cx: &mut Context<Self>) {
        let query = self.filter.read(cx).value().trim().to_lowercase();
        self.visible = self
            .tables
            .iter()
            .enumerate()
            .filter(|(_, table)| query.is_empty() || table.name.to_lowercase().contains(&query))
            .map(|(ix, _)| ix)
            .collect();
        cx.notify();
    }

    fn open_table(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let table = self.tables[ix].clone();
        self.selected_table = Some(ix);
        self.opened = Some(OpenedTable {
            table: table.clone(),
            meta: None,
            page: 0,
            total_rows: None,
            loading: false,
        });
        self.editor.update(cx, |editor, cx| editor.clear_table(cx));
        let connection = self.connection.clone();
        self.count_task = Some(cx.spawn(async move |this, cx| {
            let result = connection.count_rows(&table).await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(total) => {
                        if let Some(opened) = &mut this.opened {
                            opened.total_rows = Some(total);
                        }
                    }
                    Err(err) => this.status = format!("Counting rows failed: {err:#}").into(),
                }
                cx.notify();
            })
            .ok();
        }));
        self.load_page(0, window, cx);
    }

    /// Runs `proceed` now, or once the user agrees to drop the row editor's
    /// unsaved changes; `cancel` runs if they keep them.
    fn unless_unsaved(
        &mut self,
        proceed: Then,
        cancel: Option<Then>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.editor.read(cx).is_dirty(cx) {
            return proceed(self, window, cx);
        }
        let this = cx.entity().downgrade();
        let pending = Rc::new(RefCell::new(Some((proceed, cancel))));
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (ok_this, ok_pending) = (this.clone(), pending.clone());
            let (close_this, close_pending) = (this.clone(), pending.clone());
            alert
                .title("Discard unsaved changes?")
                .description("The row being edited has changes that have not been saved.")
                .ok_text("Discard")
                .show_cancel(true)
                .on_ok(move |_, window, cx| {
                    if let Some((proceed, _)) = ok_pending.borrow_mut().take() {
                        ok_this
                            .update(cx, |this, cx| proceed(this, window, cx))
                            .ok();
                    }
                    true
                })
                // Runs after OK as well, by then `pending` is empty.
                .on_close(move |_, window, cx| {
                    if let Some((_, Some(cancel))) = close_pending.borrow_mut().take() {
                        close_this
                            .update(cx, |this, cx| cancel(this, window, cx))
                            .ok();
                    }
                })
        });
    }

    fn select_row(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let previous = self.editor.read(cx).row();
        if previous == Some(ix) {
            return;
        }
        // Keeping the edits puts the grid's highlight back on the edited row.
        let cancel = previous.map(|previous| -> Then {
            Box::new(move |this, _, cx| {
                this.grid
                    .update(cx, |state, cx| state.set_selected_row(previous, cx))
            })
        });
        self.unless_unsaved(
            Box::new(move |this, window, cx| {
                let values = this.grid.read(cx).delegate().row(ix).map(<[_]>::to_vec);
                if let Some(values) = values {
                    this.editor
                        .update(cx, |editor, cx| editor.show_row(ix, &values, window, cx));
                }
            }),
            cancel,
            window,
            cx,
        );
    }

    fn load_page(&mut self, page: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(opened) = &mut self.opened else {
            return;
        };
        opened.page = page;
        opened.loading = true;
        let table = opened.table.clone();
        let meta = opened.meta.clone();
        self.status = format!("Loading {}…", table.qualified_name()).into();
        self.grid.update(cx, |state, cx| {
            state.delegate_mut().set_loading(true);
            cx.notify();
        });
        self.editor.update(cx, |editor, cx| editor.clear(cx));
        let connection = self.connection.clone();
        self.rows_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = async {
                let (meta, is_new) = match meta {
                    Some(meta) => (meta, false),
                    None => {
                        let primary_key = connection.primary_key(&table).await?;
                        let columns = connection.columns(&table).await?;
                        let meta = TableMeta {
                            primary_key,
                            columns,
                        };
                        (Rc::new(meta), true)
                    }
                };
                let rows = connection
                    .table_page(&table, &meta.primary_key, page * PAGE_SIZE, PAGE_SIZE)
                    .await?;
                anyhow::Ok((meta, is_new, rows))
            }
            .await;
            this.update_in(cx, |this, window, cx| {
                let Some(opened) = &mut this.opened else {
                    return;
                };
                opened.loading = false;
                this.status = match result {
                    Ok((meta, is_new, rows)) => {
                        if is_new {
                            this.editor.update(cx, |editor, cx| {
                                editor.set_table(table.clone(), meta.clone(), window, cx)
                            });
                        }
                        opened.meta = Some(meta);
                        let first = page * PAGE_SIZE + 1;
                        let status = match rows.rows.len() as u64 {
                            0 => format!("{} · no rows", table.qualified_name()),
                            n => format!(
                                "{} · rows {first}–{}",
                                table.qualified_name(),
                                first + n - 1
                            ),
                        };
                        this.grid.update(cx, |state, cx| {
                            let has_rows = !rows.rows.is_empty();
                            state.delegate_mut().set_result(rows);
                            state.refresh(cx);
                            state.clear_selection(cx);
                            if has_rows {
                                state.scroll_to_row(0, cx);
                            }
                        });
                        status.into()
                    }
                    Err(err) => {
                        this.grid.update(cx, |state, cx| {
                            state.delegate_mut().set_loading(false);
                            cx.notify();
                        });
                        format!("Query failed: {err:#}").into()
                    }
                };
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn render_pager(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let opened = self.opened.as_ref()?;
        let total_pages = opened.total_pages();
        let theme = cx.theme();
        Some(
            h_flex()
                .h_9()
                .px_3()
                .gap_3()
                .justify_between()
                .border_t_1()
                .border_color(theme.border)
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(match opened.total_rows {
                    Some(total) => format!("{total} rows"),
                    None => "Counting rows…".into(),
                })
                .child(div().flex_1())
                .child(
                    h_flex()
                        .gap_3()
                        .child(match total_pages {
                            Some(pages) => format!("Page {} of {pages}", opened.page + 1),
                            None => format!("Page {}", opened.page + 1),
                        })
                        .child(
                            Pagination::new("pager")
                                .small()
                                .compact()
                                .current_page(opened.page as usize + 1)
                                .total_pages(total_pages.unwrap_or(1) as usize)
                                // Paging needs the total and the key order the
                                // first page established.
                                .disabled(
                                    opened.loading
                                        || total_pages.is_none()
                                        || opened.meta.is_none(),
                                )
                                .on_click(cx.listener(|this, page: &usize, window, cx| {
                                    let page = *page as u64 - 1;
                                    this.unless_unsaved(
                                        Box::new(move |this, window, cx| {
                                            this.load_page(page, window, cx)
                                        }),
                                        None,
                                        window,
                                        cx,
                                    );
                                })),
                        ),
                )
                .child(
                    Button::new("toggle-row-editor")
                        .ghost()
                        .xsmall()
                        .icon(if self.show_editor {
                            IconName::PanelRightClose
                        } else {
                            IconName::PanelRightOpen
                        })
                        .tooltip(if self.show_editor {
                            "Hide row editor"
                        } else {
                            "Show row editor"
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.show_editor = !this.show_editor;
                            cx.notify();
                        })),
                ),
        )
    }

    fn render_table_items(
        &mut self,
        range: Range<usize>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<ListItem> {
        self.visible[range]
            .iter()
            .map(|&ix| {
                let table = &self.tables[ix];
                let icon = if table.is_view {
                    IconName::Eye
                } else {
                    IconName::LayoutDashboard
                };
                ListItem::new(ix)
                    .selected(self.selected_table == Some(ix))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(Icon::new(icon).small())
                            .child(div().truncate().child(table.name.clone())),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.unless_unsaved(
                            Box::new(move |this, window, cx| this.open_table(ix, window, cx)),
                            None,
                            window,
                            cx,
                        )
                    }))
            })
            .collect()
    }
}

impl Render for Workspace {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pager = self.render_pager(cx);
        let theme = cx.theme();
        let sidebar = v_flex()
            .size_full()
            .bg(theme.sidebar)
            .child(
                v_flex()
                    .p_2()
                    .gap_2()
                    .child(
                        Select::new(&self.schema_select)
                            .small()
                            .placeholder("Schema")
                            .search_placeholder("Search schemas")
                            .menu_max_h(px(400.)),
                    )
                    .child(
                        Input::new(&self.filter)
                            .small()
                            .cleanable(true)
                            .prefix(Icon::new(IconName::Search).small()),
                    ),
            )
            .child(
                uniform_list(
                    "tables",
                    self.visible.len(),
                    cx.processor(Self::render_table_items),
                )
                .flex_1()
                .px_1(),
            );

        v_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .text_sm()
            .child(
                div().flex_1().min_h_0().child(
                    h_resizable("workspace")
                        .child(
                            resizable_panel()
                                .size(px(260.))
                                .size_range(px(160.)..px(480.))
                                .child(sidebar),
                        )
                        .child(
                            resizable_panel().child(
                                v_flex()
                                    .size_full()
                                    .child(
                                        div().flex_1().min_h_0().child(DataTable::new(&self.grid)),
                                    )
                                    .children(pager),
                            ),
                        )
                        .child(
                            resizable_panel()
                                .visible(self.show_editor && self.opened.is_some())
                                .size(px(340.))
                                .size_range(px(260.)..px(720.))
                                .child(self.editor.clone()),
                        ),
                ),
            )
            .child(
                h_flex()
                    .h_8()
                    .px_2()
                    .gap_3()
                    .border_t_1()
                    .border_color(theme.border)
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(
                        Button::new("disconnect")
                            .ghost()
                            .xsmall()
                            .icon(IconName::ArrowLeft)
                            .label("Disconnect")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.unless_unsaved(
                                    Box::new(|_, _, cx| cx.emit(WorkspaceEvent::Disconnect)),
                                    None,
                                    window,
                                    cx,
                                )
                            })),
                    )
                    .child(div().text_color(theme.foreground).child(self.title.clone()))
                    .child(div().flex_1().truncate().child(self.status.clone())),
            )
    }
}
