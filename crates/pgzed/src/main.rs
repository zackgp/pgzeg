mod app_view;
mod connection_manager;
mod data_grid;
mod row_editor;
mod workspace;

use gpui_kit::*;
use pgzed_store::ConnectionStore;

use crate::app_view::{APP_TITLE, AppView};

fn main() {
    let path = pgzed_store::default_path().expect("no application data directory on this system");
    let store = ConnectionStore::open(&path)
        .unwrap_or_else(|err| panic!("cannot open {}: {err:#}", path.display()));

    application().with_assets(assets::Assets).run(move |cx| {
        init(cx);

        let bounds = Bounds::centered(None, size(px(1200.), px(760.)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some(APP_TITLE.into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        open_window(options, cx, |window, cx| {
            cx.new(|cx| AppView::new(store, window, cx))
        })
        .expect("failed to open the main window");

        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        cx.activate(true);
    });
}
