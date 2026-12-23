//! Actions the UI triggers: opening tabs, running a console query, and the
//! ERD node menu.
//!
//! Split out of `app.rs` — each takes its state explicitly rather than through
//! `&mut App`, so they read (and test) independently of the event loop.

use std::sync::Arc;
use std::time::Instant;

use crate::config::AppConfig;
use crate::driver::Page;
use crate::sql::{is_destructive_for, quote_ident};
use ratatui::layout::Rect;

use crate::ui::screens::explorer::{FocusedPane, TreeNodeKind, WorkspaceTab};
use crate::ui::widgets::toast::{ToastKind, Toasts};

/// Open a collection (table OR view) as a data tab: focus it if already
/// open, otherwise fetch column metadata + first page and push a `DataTab`.
/// Shared by the tree Enter handler (Table & View nodes) and the object
/// search — one construction path for every tab.
pub async fn open_collection_tab(
    exp: &mut crate::ui::screens::explorer::ExplorerState,
    drv: &Arc<dyn crate::driver::Driver>,
    cref: crate::driver::CollectionRef,
    page_size: u64,
    read_only: bool,
) -> Result<(), String> {
    if let Some(existing_idx) = exp.tabs.iter().position(|t| match t {
        WorkspaceTab::Table(tab) => tab.collection == cref,
        _ => false,
    }) {
        exp.active_tab_index = existing_idx;
        exp.focused_pane = FocusedPane::Workspace;
        return Ok(());
    }
    let meta_res = drv.collection_meta(&cref).await;
    let rec_res = drv
        .records(&cref, Page { offset: 0, limit: page_size, filter: None })
        .await
        .map_err(|e| format!("{e:#}"))?;
    let (column_meta, foreign_keys) = meta_res
        .map(|m| (m.columns, m.foreign_keys))
        .unwrap_or_default();
    // Feed the console autocomplete with this table's column names.
    exp.column_cache.insert(
        format!("{}.{}", cref.namespace, cref.name),
        column_meta.iter().map(|c| c.name.clone()).collect(),
    );
    let mut tab = crate::ui::screens::explorer::DataTab {
        collection: cref,
        page: rec_res.clone(),
        selected_row: 0,
        selected_col: 0,
        scroll_offset_x: 0,
        column_meta,
        foreign_keys,
        sort_keys: Vec::new(),
        row_filter: None,
        filter_modal: None,
        read_only,
        grid_hit_area: None,
        grid_col_rects: Vec::new(),
        col_widths: std::collections::HashMap::new(),
        row_detail: false,
        row_detail_scroll: 0,
        search_query: String::new(),
        search_editing: false,
        search_buffer: Default::default(),
    };
    tab.set_page(rec_res);
    exp.tabs.push(WorkspaceTab::Table(tab));
    exp.active_tab_index = exp.tabs.len().saturating_sub(1);
    exp.focused_pane = FocusedPane::Workspace;
    Ok(())
}

/// Index of the ERD context-menu item at screen cell `(col, row)`, or `None`
/// when the cell is outside the menu or on its border.
pub fn erd_menu_item_at(rect: Rect, col: u16, row: u16) -> Option<usize> {
    if col < rect.x || col >= rect.x + rect.width || row < rect.y || row >= rect.y + rect.height {
        return None;
    }
    // Row 0 is the top border; items start on the next line.
    let idx = row.checked_sub(rect.y + 1)? as usize;
    (idx < crate::ui::screens::explorer::ERD_MENU_OPTIONS.len()).then_some(idx)
}

/// An in-flight console query. Execution runs on its own task so the event
/// loop keeps drawing (spinner, elapsed time) and stays able to accept the
/// keystroke that cancels it.
pub struct QueryRun {
    pub rx: tokio::sync::mpsc::Receiver<Result<Vec<crate::driver::QueryResult>, String>>,
    pub handle: tokio::task::JoinHandle<()>,
    /// Tab the results belong to — the user may switch tabs while it runs.
    pub tab: usize,
    pub started: Instant,
    pub query_text: String,
    /// Namespace the run executes against, captured at start. The retry after
    /// a reconnect must reuse it: reconnecting rebuilds the tree with the
    /// selection reset, so re-deriving from the tree would silently run the
    /// query in the first database instead of the user's.
    pub active_ns: crate::driver::Namespace,
    /// True when this run is itself the single automatic retry after a
    /// reconnect — a retry that fails must NOT trigger another reconnect,
    /// or a dead server would reconnect-loop forever.
    pub is_retry: bool,
}

/// Validate the active console's SQL and start executing it in the background.
///
/// Everything that needs the UI (the destructive-statement guard, empty input,
/// the multi-statement warning) happens here, synchronously; only the actual
/// round trips move to a task. `run` receives the handle to poll.
/// How much of the console buffer a run covers.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RunScope {
    /// Everything in the editor, `;`-separated (F5).
    Buffer,
    /// Only the statement the caret is in (Ctrl+Enter / Alt+Enter) — the
    /// console-as-scratchpad workflow, and the reason a buffer that also
    /// holds a `DELETE` is safe to keep around.
    AtCursor,
}

pub fn start_console_query(
    exp: &mut crate::ui::screens::explorer::ExplorerState,
    drv: &Arc<dyn crate::driver::Driver>,
    toasts: &mut Toasts,
    run: &mut Option<QueryRun>,
    use_tx: bool,
    scope: RunScope,
) {
    // Only one query at a time: starting a second would orphan the first,
    // leaving its console spinning forever with no way to cancel it.
    if run.is_some() {
        toasts.push(
            ToastKind::Warning,
            "a query is already running — press Esc to cancel it".to_string(),
        );
        return;
    }
    // Find the active database from the selected tree node, else the first.
    let active_ns = if let Some(ns) = exp.selected_node().and_then(|n| n.kind.namespace()) {
        ns.clone()
    } else {
        exp.namespaces
            .first()
            .cloned()
            .unwrap_or(crate::driver::Namespace("mysql".to_string()))
    };

    let dialect = drv.console_dialect();
    let Some(WorkspaceTab::Console(console)) = exp.active_tab() else {
        return;
    };
    let buffer = console.text();
    let mut narrowed_of = None;
    let query_text = match scope {
        RunScope::Buffer => buffer,
        RunScope::AtCursor => {
            let offset =
                crate::console::offset_of(&buffer, console.cursor_row, console.cursor_col);
            match crate::console::statement_at(dialect, &buffer, offset) {
                Some((span, stmt)) => {
                    // Only worth saying when the buffer holds more than the
                    // one statement — otherwise the two scopes are identical.
                    let all = crate::console::statement_spans(dialect, &buffer)
                        .into_iter()
                        .filter(|r| !buffer[r.clone()].trim().is_empty())
                        .collect::<Vec<_>>();
                    if all.len() > 1 {
                        let n = all.iter().position(|r| r.start == span.start).unwrap_or(0) + 1;
                        narrowed_of = Some((n, all.len()));
                    }
                    stmt
                }
                None => buffer,
            }
        }
    };

    // Destructive statement guard: DROP / TRUNCATE / DELETE-without-WHERE must
    // be confirmed first. Reuses the SQL-confirm modal with a placeholder
    // collection — that path only needs the namespace.
    if is_destructive_for(dialect, &query_text) {
        toasts.push(
            ToastKind::Warning,
            "destructive statement detected — confirm to execute".to_string(),
        );
        exp.sql_confirm_modal = Some(crate::ui::screens::explorer::SqlConfirmModalState {
            collection: crate::driver::CollectionRef {
                namespace: active_ns,
                name: "(console)".to_string(),
            },
            sql_query: query_text,
            row_idx: 0,
            return_to: None,
        });
        return;
    }

    // Split on `;` and drop pure comments, so a script of only comments is
    // reported as empty rather than "succeeding" with nothing.
    let statements: Vec<String> =
        crate::console::split_statements_for(dialect, &query_text)
            .into_iter()
            .filter(|s| !crate::console::is_comment_only(s))
            .collect();

    let tab = exp.active_tab_index;
    let Some(WorkspaceTab::Console(console)) = exp.active_tab_mut() else {
        return;
    };
    if statements.is_empty() {
        console.is_executing = false;
        console.execution_error = Some("empty query — nothing to execute".to_string());
        console.results = Vec::new();
        console.last_result = None;
        console.active_result = 0;
        toasts.push(
            ToastKind::Warning,
            "empty query — nothing to execute".to_string(),
        );
        return;
    }
    // Stateful scripts (SET @x, manual BEGIN..COMMIT) run on separate pooled
    // connections, so session state doesn't persist — warn up front. Inside an
    // interactive transaction every statement shares one connection, so the
    // warning doesn't apply there.
    if statements.len() > 1 && !use_tx {
        toasts.push(
            ToastKind::Warning,
            "multi-statement: SET @x / BEGIN..COMMIT won't persist between statements".to_string(),
        );
    }
    if let Some((n, total)) = narrowed_of {
        toasts.push(
            ToastKind::Info,
            format!("running statement {n} of {total} (F5 runs all)"),
        );
    }
    console.is_executing = true;
    console.execution_error = None;

    let (tx, rx) = tokio::sync::mpsc::channel(1);
    let drv = drv.clone();
    let run_ns = active_ns.clone();
    let handle = tokio::spawn(async move {
        // Autocommit off → the whole run lives in a lazily-opened transaction
        // on a dedicated connection, until the user commits or rolls back.
        // A transaction may already be open from a previous run — that is the
        // point of the mode — so only BEGIN when none is.
        if use_tx
            && !drv.in_tx().await
            && let Err(e) = drv.begin_tx().await
        {
            let _ = tx
                .send(Err(format!("failed to begin transaction: {e:#}")))
                .await;
            return;
        }
        let mut results = Vec::new();
        let mut outcome = Ok(Vec::new());
        for stmt in &statements {
            match drv.execute(&run_ns, stmt).await {
                Ok(r) => results.push(r),
                Err(e) => {
                    outcome = Err(format!("{e:#}"));
                    break;
                }
            }
        }
        if outcome.is_ok() {
            outcome = Ok(results);
        }
        let _ = tx.send(outcome).await;
    });

    *run = Some(QueryRun {
        rx,
        handle,
        tab,
        started: Instant::now(),
        query_text,
        active_ns,
        is_retry: false,
    });
}

/// Re-run a console query that failed on a dropped connection, after
/// `try_reconnect` put a fresh driver in place. The new run is flagged
/// `is_retry` so a second failure is reported, not reconnected again.
///
/// `active_ns` comes from the failed run's `QueryRun` — never re-derived from
/// the tree, which `try_reconnect` has just rebuilt with the selection reset.
pub fn retry_console_query(
    exp: &mut crate::ui::screens::explorer::ExplorerState,
    drv: &Arc<dyn crate::driver::Driver>,
    run: &mut Option<QueryRun>,
    tab: usize,
    query_text: &str,
    active_ns: crate::driver::Namespace,
    use_tx: bool,
) {
    let statements: Vec<String> =
        crate::console::split_statements_for(drv.console_dialect(), query_text)
            .into_iter()
            .filter(|s| !crate::console::is_comment_only(s))
            .collect();
    if statements.is_empty() {
        return;
    }
    // The console's error state was set by the failed run; clear it so the
    // tab goes back to "executing" while the retry is in flight.
    if let Some(WorkspaceTab::Console(console)) = exp.tabs.get_mut(tab) {
        console.is_executing = true;
        console.execution_error = None;
    }

    let (tx, rx) = tokio::sync::mpsc::channel(1);
    let drv = drv.clone();
    let run_ns = active_ns.clone();
    let handle = tokio::spawn(async move {
        if use_tx
            && !drv.in_tx().await
            && let Err(e) = drv.begin_tx().await
        {
            let _ = tx
                .send(Err(format!("failed to begin transaction: {e:#}")))
                .await;
            return;
        }
        let mut results = Vec::new();
        let mut outcome = Ok(Vec::new());
        for stmt in &statements {
            match drv.execute(&run_ns, stmt).await {
                Ok(r) => results.push(r),
                Err(e) => {
                    outcome = Err(format!("{e:#}"));
                    break;
                }
            }
        }
        if outcome.is_ok() {
            outcome = Ok(results);
        }
        let _ = tx.send(outcome).await;
    });

    *run = Some(QueryRun {
        rx,
        handle,
        tab,
        started: Instant::now(),
        query_text: query_text.to_string(),
        active_ns,
        is_retry: true,
    });
}

/// Apply a finished query to the console it was started from.
pub fn finish_console_query(
    exp: &mut crate::ui::screens::explorer::ExplorerState,
    toasts: &mut Toasts,
    config: &mut AppConfig,
    conn_name: Option<&String>,
    tab: usize,
    query_text: &str,
    outcome: Result<Vec<crate::driver::QueryResult>, String>,
) {
    // Tabs can be closed while a query runs, which shifts every later index —
    // so the slot alone is not proof it is the same console. Requiring it to
    // still be marked executing stops results landing in an unrelated tab.
    let stale = !matches!(
        exp.tabs.get(tab),
        Some(WorkspaceTab::Console(c)) if c.is_executing
    );
    if stale {
        toasts.push(
            ToastKind::Info,
            "query finished, but its console tab is gone".to_string(),
        );
        return;
    }
    let Some(WorkspaceTab::Console(console)) = exp.tabs.get_mut(tab) else {
        return;
    };
    console.is_executing = false;
    // A new result invalidates everything the old one anchored: an expanded
    // row whose record no longer exists renders nothing while still eating
    // every key, and a search from the previous result would highlight cells
    // it was never run against.
    console.row_detail = false;
    console.row_detail_scroll = 0;
    console.search_query.clear();
    console.search_editing = false;
    console.search_buffer.clear();
    console.refresh_search_matches();
    match outcome {
        Ok(results) => {
            console.last_result = results.first().cloned();
            console.active_result = 0;
            console.results = results;
            console.execution_error = None;
            console.result_selected_row = 0;
            console.result_selected_col = 0;
            console.result_scroll_x = 0;
            console.result_scroll_y = 0;
            // Recorded to history here rather than on disk per query —
            // re-serializing the whole config every run is too costly; it is
            // saved once on exit.
            if let Some(conn) = conn_name {
                config.push_history(conn, query_text);
            }
            toasts.push(ToastKind::Success, "query executed".to_string());
        }
        Err(e) => {
            // Don't leave stale results visible under the error.
            console.execution_error = Some(e);
            console.results = Vec::new();
            console.last_result = None;
            console.active_result = 0;
            toasts.push(ToastKind::Error, "query failed".to_string());
        }
    }
}

/// Move a grid's column selection one step and keep it inside the rendered
/// window. Shared by the h/l keys and horizontal scrolling so the viewport
/// never desyncs from the selection.
pub fn step_column(
    selected: &mut usize,
    scroll_x: &mut usize,
    n_columns: usize,
    area: Option<Rect>,
    right: bool,
) {
    if n_columns == 0 {
        return;
    }
    if right {
        if *selected + 1 < n_columns {
            *selected += 1;
        }
    } else {
        *selected = selected.saturating_sub(1);
    }
    // Columns render at a 16-cell minimum, which is what decides how many fit.
    let max_visible = area.map(|r| (r.width / 16).max(1) as usize).unwrap_or(6);
    if *selected < *scroll_x {
        *scroll_x = *selected;
    } else if *selected >= *scroll_x + max_visible {
        *scroll_x = selected.saturating_sub(max_visible - 1);
    }
}

/// Open (or toggle) whatever the tree has selected: expand a schema, open a
/// table/view as a data tab, or show a routine/sequence definition.
///
/// Shared by Enter/Space and by a mouse click, so clicking a table does the
/// same thing as selecting it and pressing Enter.
///
/// Returns the error message when opening a table/view failed — the caller
/// decides whether to toast it or reconnect-and-retry. Other node kinds keep
/// reporting through toasts internally.
pub async fn open_tree_node(
    exp: &mut crate::ui::screens::explorer::ExplorerState,
    drv: &Arc<dyn crate::driver::Driver>,
    toasts: &mut Toasts,
    page_size: u64,
) -> Option<String> {
    if let Some(node) = exp.selected_node() {
        match &node.kind {
            TreeNodeKind::Database(ns) => {
                let ns_clone = ns.clone();
                let is_expanded = node.is_expanded;
                // Fetch every object type the first time this
                // schema is expanded — and retry on re-expand
                // (no permanent gate on `tables`), so a transient
                // view/routine listing failure is re-attempted.
                if !is_expanded {
                    if let Some(n) = exp.tree_nodes.iter_mut().find(|n| match &n.kind {
                        TreeNodeKind::Database(d) => d == &ns_clone,
                        _ => false,
                    }) {
                        n.is_loading = true;
                    }
                    let drv_clone = drv.clone();
                    // 4 round trips in parallel instead of serial.
                    let (tables, views, routines, seqs) = tokio::join!(
                        drv_clone.collections(&ns_clone),
                        drv_clone.list_views(&ns_clone),
                        drv_clone.list_routines(&ns_clone),
                        drv_clone.list_sequences(&ns_clone),
                    );
                    if let Ok(t) = tables {
                        exp.tables.insert(ns_clone.0.clone(), t);
                    }
                    if let Ok(v) = views {
                        exp.views.insert(ns_clone.0.clone(), v);
                    }
                    if let Ok(r) = routines {
                        exp.routines.insert(ns_clone.0.clone(), r);
                    }
                    if let Ok(s) = seqs {
                        exp.sequences.insert(ns_clone.0.clone(), s);
                    }
                    if let Some(n) = exp.tree_nodes.iter_mut().find(|n| match &n.kind {
                        TreeNodeKind::Database(d) => d == &ns_clone,
                        _ => false,
                    }) {
                        n.is_loading = false;
                    }
                }
                if let Some(n) = exp.tree_nodes.iter_mut().find(|n| match &n.kind {
                    TreeNodeKind::Database(d) => d == &ns_clone,
                    _ => false,
                }) {
                    n.is_expanded = !is_expanded;
                }
                exp.rebuild_tree_nodes();

                // Restore selection index to the toggled database item
                if let Some(new_idx) = exp.tree_nodes.iter().position(|n| match &n.kind {
                    TreeNodeKind::Database(d) => d == &ns_clone,
                    _ => false,
                }) {
                    exp.selected_tree_index = new_idx;
                }
            }
            TreeNodeKind::View(cref) => {
                // A view opens like a table (SELECT *).
                if let Err(e) = open_collection_tab(
                    exp,
                    drv,
                    cref.clone(),
                    page_size,
                    true, // views are read-only
                )
                .await
                {
                    return Some(format!("failed to load view: {e}"));
                }
            }
            TreeNodeKind::Routine(cref) => {
                let cref_clone = cref.clone();
                let drv_clone = drv.clone();
                match drv_clone.routine_definition(&cref_clone).await {
                    Ok(ddl) => {
                        exp.ddl_popup = Some((cref_clone, ddl, 0));
                    }
                    Err(e) => {
                        toasts.push(ToastKind::Error, format!("failed to fetch routine: {e:#}"));
                    }
                }
            }
            TreeNodeKind::Sequence(cref) => {
                // Sequences have no body to render — show a stub so the
                // user at least sees the object resolved.
                exp.ddl_popup = Some((
                    cref.clone(),
                    format!("SEQUENCE {}.{}", cref.namespace, cref.name),
                    0,
                ));
            }
            // A section divider is a label; there
            // is nothing to open.
            TreeNodeKind::Section(..) => {}
            TreeNodeKind::Table(cref, _, _) => {
                if let Err(e) = open_collection_tab(
                    exp,
                    drv,
                    cref.clone(),
                    page_size,
                    false,
                )
                .await
                {
                    return Some(format!("failed to load table: {e}"));
                }
            }
        }
    }
    None
}

/// Heuristic: does this error mean the connection died (as opposed to a
/// query being wrong)? Matched on message text because sqlx surfaces
/// disconnects as opaque io/driver errors. Used to decide whether an
/// automatic reconnect-and-retry is worth attempting.
pub fn looks_like_disconnect(err: &str) -> bool {
    let e = err.to_lowercase();
    [
        "connection closed",
        "closed the connection",
        "connection reset",
        "broken pipe",
        "connection refused",
        "terminating connection",
        "server closed",
        "not connected",
        "lost connection",
        "unexpected eof",
    ]
    .iter()
    .any(|p| e.contains(p))
}

#[cfg(test)]
mod tests {
    use super::import_csv_rows;
    use crate::driver::{CollectionRef, Driver, Namespace, Page};
    use std::sync::Arc;

    /// A SQLite file with `t(id pk, name not null, note)`, and its cleanup.
    async fn sqlite(tag: &str) -> (Arc<dyn Driver>, CollectionRef, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!("dbx_{tag}_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        std::fs::File::create(&path).unwrap();
        let cfg = toml::from_str(&format!(
            "name = 't'\ndriver = 'sqlite'\ndatabase = '{}'",
            path.display()
        ))
        .unwrap();
        let drv = crate::driver::connect_driver(&cfg).await.unwrap();
        let ns = Namespace("main".to_string());
        drv.execute(&ns, "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT NOT NULL, note TEXT)")
            .await
            .unwrap();
        (drv, CollectionRef { namespace: ns, name: "t".to_string() }, path)
    }

    async fn import(drv: &Arc<dyn Driver>, t: &CollectionRef, csv: &str, auto: bool) -> Result<u64, String> {
        let columns = drv.collection_meta(t).await.unwrap().columns;
        import_csv_rows(drv, t, &columns, &crate::export::parse_csv(csv), auto).await
    }

    async fn dump(drv: &Arc<dyn Driver>, t: &CollectionRef) -> Vec<String> {
        let page = Page { offset: 0, limit: 50, filter: None };
        let rows = drv.records(t, page).await.unwrap().records;
        rows.iter()
            .map(|r| r.values.iter().map(|v| crate::sql::render_value_sql(v, "SQLite")).collect::<Vec<_>>().join(","))
            .collect()
    }

    #[tokio::test]
    async fn test_import_is_all_or_nothing_and_keeps_nulls() {
        let (drv, t, path) = sqlite("import").await;
        let err = import(&drv, &t, "id,name,note\n1,a,x\n1,b,y\n", true).await.unwrap_err();
        assert!(err.starts_with("nothing imported: row 3:"), "{err}");
        assert!(dump(&drv, &t).await.is_empty());
        assert!(!drv.in_tx().await);

        // Empty: generated key, '' where NULL is not allowed, NULL elsewhere.
        assert_eq!(import(&drv, &t, "id,name,note\n,,\"\"\n7,b,\n", true).await, Ok(2));
        assert_eq!(dump(&drv, &t).await, ["'1','',''", "'7','b',NULL"]);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn test_import_joins_an_open_transaction() {
        let (drv, t, path) = sqlite("import_tx").await;
        drv.begin_tx().await.unwrap();
        drv.execute(&t.namespace, "INSERT INTO t VALUES (1, 'mine', NULL)").await.unwrap();
        assert!(import(&drv, &t, "id,name\n2,a\n1,b\n", true).await.is_err());
        assert!(drv.in_tx().await);
        assert_eq!(import(&drv, &t, "id,name\n3,c\n", true).await, Ok(1));
        drv.commit_tx().await.unwrap();
        assert_eq!(dump(&drv, &t).await, ["'1','mine',NULL", "'3','c',NULL"]);

        // Autocommit off: left open for the user to decide.
        assert_eq!(import(&drv, &t, "id,name\n4,d\n", false).await, Ok(1));
        drv.rollback_tx().await.unwrap();
        assert_eq!(dump(&drv, &t).await.len(), 2);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn test_looks_like_disconnect() {
        for (msg, want) in [
            ("error communicating with server: Connection closed", true),
            ("pool timed out while waiting for an open connection", false),
            ("db error: ERROR: syntax error at or near \"SELCT\"", false),
            ("io error: Broken pipe (os error 32)", true),
            ("Server closed the connection unexpectedly", true),
            ("Lost connection to MySQL server during query", true),
            ("failed to BEGIN", false),
        ] {
            assert_eq!(super::looks_like_disconnect(msg), want, "for: {msg}");
        }
    }
}
/// Read every table's structure in `ns`. Errors on individual tables are
/// skipped rather than failing the whole comparison — a diff over the tables
/// we could read is more useful than no diff at all.
pub async fn collect_schema(
    drv: &Arc<dyn crate::driver::Driver>,
    ns: &crate::driver::Namespace,
) -> Vec<crate::driver::CollectionMeta> {
    let Ok(tables) = drv.collections(ns).await else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for t in tables {
        let cref = crate::driver::CollectionRef {
            namespace: ns.clone(),
            name: t.name,
        };
        if let Ok(meta) = drv.collection_meta(&cref).await {
            out.push(meta);
        }
    }
    out
}

/// The fields of one CSV row as SQL literals, `None` leaving the column out.
///
/// An empty CSV field is NULL, except where that can't be stored: a primary
/// key is left to the database to generate, and a NOT NULL column gets an
/// empty string.
fn csv_row_fields(
    headers: &[String],
    row: &[Option<String>],
    columns: &[crate::driver::ColumnMeta],
    driver_name: &str,
) -> Vec<(String, Option<String>)> {
    headers
        .iter()
        .zip(row)
        .map(|(header, value)| {
            let meta = columns.iter().find(|c| c.name.eq_ignore_ascii_case(header));
            let literal = match (value, meta) {
                (Some(text), _) => Some(crate::sql::render_text_sql(text, driver_name)),
                (None, Some(c)) if c.is_primary_key => None,
                (None, Some(c)) if !c.is_nullable => Some("''".to_string()),
                (None, _) => Some("NULL".to_string()),
            };
            (header.clone(), literal)
        })
        .collect()
}

/// Insert parsed CSV `rows` (header first) into `cref`, all or nothing.
///
/// With `autocommit` the import runs in a transaction of its own. Without it,
/// or when the user already has a transaction open, the rows join that one
/// and stay uncommitted; a failure then undoes only the import. A database
/// without transactions keeps the rows before the bad one, and the message
/// says so.
pub async fn import_csv_rows(
    drv: &Arc<dyn crate::driver::Driver>,
    cref: &crate::driver::CollectionRef,
    columns: &[crate::driver::ColumnMeta],
    rows: &[Vec<Option<String>>],
    autocommit: bool,
) -> Result<u64, String> {
    let driver_name = drv.info().name;
    let ns = &cref.namespace;
    let Some((header, data)) = rows.split_first().filter(|(_, data)| !data.is_empty()) else {
        return Err("CSV has no data rows (need a header + at least one row)".to_string());
    };
    let headers: Vec<String> = header
        .iter()
        .map(|h| h.clone().unwrap_or_default().trim().to_string())
        .collect();
    // Everything that can be checked is checked before touching the table.
    let mut statements = Vec::with_capacity(data.len());
    for (i, row) in data.iter().enumerate() {
        if row.len() != headers.len() {
            return Err(format!(
                "nothing imported: row {} has {} values, the header has {}",
                i + 2,
                row.len(),
                headers.len()
            ));
        }
        let fields = csv_row_fields(&headers, row, columns, &driver_name);
        let sql = crate::sql::build_insert_sql(cref, &fields, &driver_name)
            .ok_or_else(|| format!("nothing imported: row {} has no values", i + 2))?;
        statements.push(sql);
    }

    let sql_server = driver_name == "SQL Server";
    let transactional = driver_name != "ClickHouse";
    let joined = transactional && drv.in_tx().await;
    if joined {
        let savepoint = if sql_server {
            "SAVE TRANSACTION dbx_import"
        } else {
            "SAVEPOINT dbx_import"
        };
        drv.execute(ns, savepoint)
            .await
            .map_err(|e| format!("nothing imported: {}", e.root_cause()))?;
    } else if transactional {
        drv.begin_tx()
            .await
            .map_err(|e| format!("nothing imported: {}", e.root_cause()))?;
    }

    for (i, sql) in statements.iter().enumerate() {
        let Err(e) = drv.execute(ns, sql).await else {
            continue;
        };
        // Just the cause: the full chain starts with the statement and gets
        // cut off before the reason.
        let cause = format!("row {}: {}", i + 2, e.root_cause());
        if !transactional {
            return Err(format!("import stopped, {i} rows were kept. {cause}"));
        }
        let undone = if !joined {
            drv.rollback_tx().await
        } else {
            let rollback = if sql_server {
                "ROLLBACK TRANSACTION dbx_import"
            } else {
                "ROLLBACK TO SAVEPOINT dbx_import"
            };
            drv.execute(ns, rollback).await.map(|_| ())
        };
        return Err(match undone {
            Ok(()) => format!("nothing imported: {cause}"),
            Err(undo) => format!("import failed and could not be undone ({}): {cause}", undo.root_cause()),
        });
    }
    if transactional && !joined && autocommit {
        drv.commit_tx()
            .await
            .map_err(|e| format!("import could not be committed: {}", e.root_cause()))?;
    }
    Ok(data.len() as u64)
}

/// Run one action from the ERD node context menu. Shared by the keyboard
/// (`Enter`) and mouse (click) paths so both behave identically.
pub async fn run_erd_menu_action(
    exp: &mut crate::ui::screens::explorer::ExplorerState,
    drv: &Arc<dyn crate::driver::Driver>,
    toasts: &mut Toasts,
    page_size: u64,
    cref: crate::driver::CollectionRef,
    selected: usize,
) {
    match selected {
        // View DDL
        0 => match drv.definition(&cref).await {
            Ok(ddl) => exp.ddl_popup = Some((cref, ddl, 0)),
            Err(e) => toasts.push(ToastKind::Error, format!("failed to fetch DDL: {e:#}")),
        },
        // Open table (list rows)
        1 => {
            if let Err(e) = open_collection_tab(exp, drv, cref, page_size, false).await {
                toasts.push(ToastKind::Error, format!("failed to open table: {e}"));
            }
        }
        // Edit schema
        2 => {
            if !exp
                .driver_capabilities
                .contains(crate::driver::Capabilities::DDL)
            {
                toasts.push(
                    ToastKind::Warning,
                    "this driver does not support editing schema".to_string(),
                );
                return;
            }
            match drv.collection_meta(&cref).await {
                Ok(meta) => {
                    exp.schema_edit_modal =
                        Some(crate::ui::screens::explorer::SchemaEditModalState {
                            collection: cref,
                            columns: meta.columns,
                            selected: 0,
                            drop_cols: Vec::new(),
                            add_cols: Vec::new(),
                            type_changes: Vec::new(),
                            rename_table: None,
                            input: None,
                        });
                }
                Err(e) => toasts.push(
                    ToastKind::Error,
                    format!("failed to fetch table schema: {e:#}"),
                ),
            }
        }
        // Delete table (DROP TABLE via the SQL-confirm modal)
        3 => {
            if !exp
                .driver_capabilities
                .contains(crate::driver::Capabilities::DDL)
            {
                toasts.push(
                    ToastKind::Warning,
                    "this driver does not support dropping tables".to_string(),
                );
                return;
            }
            let driver_name = drv.info().name.clone();
            let q_ns = quote_ident(&cref.namespace.0, &driver_name);
            let q_tbl = quote_ident(&cref.name, &driver_name);
            exp.sql_confirm_modal = Some(crate::ui::screens::explorer::SqlConfirmModalState {
                collection: cref,
                sql_query: format!("DROP TABLE {q_ns}.{q_tbl};"),
                row_idx: 0,
                return_to: None,
            });
        }
        _ => {}
    }
}
/// Re-fetch the active table tab's current page (shared by insert-row,
/// sql-confirm and CSV-import so page-offset semantics stay consistent).
pub async fn refresh_table_page(
    exp: &mut crate::ui::screens::explorer::ExplorerState,
    drv: &Arc<dyn crate::driver::Driver>,
    cref: &crate::driver::CollectionRef,
) {
    if let Some(WorkspaceTab::Table(t)) = exp.active_tab_mut() {
        if t.collection == *cref {
            let cur_page = Page {
                offset: t.page.page * t.page.page_size,
                limit: t.page.page_size,
                filter: t.row_filter.clone(),
            };
            if let Ok(refreshed) = drv.records(cref, cur_page).await {
                t.set_page(refreshed);
            }
        }
    }
}
