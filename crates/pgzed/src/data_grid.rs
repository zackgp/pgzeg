use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::table::{Column, TableDelegate, TableState};
use gpui_kit::*;
use pgzed_db::QueryResult;

/// Feeds a [`QueryResult`] to the virtualized `DataTable`.
#[derive(Default)]
pub struct ResultGrid {
    columns: Vec<SharedString>,
    rows: Vec<Vec<Option<SharedString>>>,
    loading: bool,
}

impl ResultGrid {
    pub fn set_result(&mut self, result: QueryResult) {
        self.columns = result.columns.into_iter().map(Into::into).collect();
        self.rows = result
            .rows
            .into_iter()
            .map(|row| row.into_iter().map(|v| v.map(Into::into)).collect())
            .collect();
        self.loading = false;
    }

    pub fn set_loading(&mut self, loading: bool) {
        self.loading = loading;
    }

    pub fn row(&self, row_ix: usize) -> Option<&[Option<SharedString>]> {
        self.rows.get(row_ix).map(Vec::as_slice)
    }

    pub fn set_row(&mut self, row_ix: usize, values: Vec<Option<SharedString>>) {
        if let Some(row) = self.rows.get_mut(row_ix) {
            *row = values;
        }
    }

    fn cell(&self, row_ix: usize, col_ix: usize) -> Option<&SharedString> {
        self.rows.get(row_ix)?.get(col_ix)?.as_ref()
    }
}

impl TableDelegate for ResultGrid {
    fn columns_count(&self, _: &App) -> usize {
        self.columns.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rows.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        // Keyed by position: a result set may repeat a column name.
        Column::new(format!("c{col_ix}"), self.columns[col_ix].clone()).width(px(160.))
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let cell = div().w_full().truncate();
        match self.cell(row_ix, col_ix) {
            Some(value) => cell.child(value.clone()),
            None => cell.text_color(cx.theme().muted_foreground).child("NULL"),
        }
    }

    fn cell_label(&self, row_ix: usize, col_ix: usize, _: &App) -> Option<SharedString> {
        Some(self.cell(row_ix, col_ix).cloned().unwrap_or("NULL".into()))
    }

    fn cell_text(&self, row_ix: usize, col_ix: usize, _: &App) -> String {
        self.cell(row_ix, col_ix)
            .map(ToString::to_string)
            .unwrap_or_default()
    }

    fn loading(&self, _: &App) -> bool {
        self.loading
    }
}
