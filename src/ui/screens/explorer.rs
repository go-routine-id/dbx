//! Screen S2: Database Explorer Tree & Tabbed Data Grid Workspace.
//! Keyboard-first DataGrip-like navigation: Tree on the left, Data Grid / Tabs on the right.

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Cell, Clear, Paragraph, Row as TableRow, Table, TableState,
};

use crate::driver::{
    Collection, CollectionRef, ColumnMeta, FilterOp, Namespace, Record, RecordPage, RowFilter, Value,
};
use crate::export::ExportFormat;
use crate::theme::Theme;
use crate::ui::screens::erd::{self, ErdTab};
use crate::ui::screens::query::{self, QueryConsole};
use crate::ui::widgets::text_input::TextInput;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusedPane {
    Tree,
    Workspace,
}

#[derive(Clone, Debug)]
pub struct ExportModalState {
    pub format: ExportFormat,
    pub target_path: TextInput,
    pub active_field: usize, // 0: Format selector, 1: Path input
    /// The table to export in full; `None` for a console result.
    pub source: Option<crate::export::ExportSource>,
    /// Set when the user pressed Enter on an existing path and we asked them
    /// to confirm overwriting. Cleared when the modal is (re)opened.
    pub confirm_overwrite: bool,
}

#[derive(Clone, Debug)]
pub struct CellEditModalState {
    pub collection: CollectionRef,
    pub column_name: String,
    /// The column's SQL data type (e.g. VARCHAR(64), TIMESTAMP) — shown so
    /// the user knows what kind of value is expected.
    pub data_type: String,
    /// Position in the DISPLAYED rows; shown to the user, never used to find
    /// the row again.
    pub row_idx: usize,
    /// Columns and values of the row being edited, captured on open. The
    /// UPDATE targets exactly this row, whatever the grid does meanwhile.
    pub columns: Vec<String>,
    pub row: Record,
    /// The cell's value before editing.
    pub original: Value,
    pub input: TextInput,
    /// The cell will be set to NULL; `input` is ignored while this is set.
    pub is_null: bool,
    /// Whether the column allows NULL. When true, the user can press `Ctrl+N`
    /// inside the modal to set the cell to NULL. The SQL preview then emits
    /// `SET col = NULL` instead of `SET col = '<value>'`.
    pub is_nullable: bool,
    /// `true` when the column's type is boolean — the modal renders a
    /// true/false(/NULL) dropdown instead of a free-text input.
    pub is_boolean: bool,
    /// Active dropdown option: 0=true, 1=false, 2=NULL (only when nullable).
    pub bool_selection: usize,
}

/// What the event loop has to do after the cell editor consumed a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellEditOutcome {
    Continue,
    Close,
    /// NULL was requested on a NOT NULL column.
    NotNullable,
}

impl CellEditModalState {
    /// The edited value in the form `sql::render_buffer_sql` takes: the text,
    /// or `NULL_SENTINEL` for SQL NULL.
    pub fn value(&self) -> String {
        if self.is_boolean {
            match self.bool_selection {
                0 => "true".to_string(),
                1 => "false".to_string(),
                _ => crate::app::NULL_SENTINEL.to_string(),
            }
        } else if self.is_null {
            crate::app::NULL_SENTINEL.to_string()
        } else {
            self.input.text()
        }
    }

    /// True when saving would write back what is already there. Compares
    /// against the original VALUE, so the text "NULL" is not SQL NULL.
    pub fn is_unchanged(&self) -> bool {
        let new = self.value();
        match &self.original {
            Value::Null => new == crate::app::NULL_SENTINEL,
            other => new != crate::app::NULL_SENTINEL && new == other.display_str(),
        }
    }

    /// Text the editor starts from. NULL has no text of its own.
    pub fn initial_input(original: &Value) -> TextInput {
        match original {
            Value::Null => TextInput::new(""),
            other => TextInput::new(&other.display_str()),
        }
    }

    pub fn paste(&mut self, text: &str) {
        if self.is_boolean {
            return;
        }
        self.start_typing();
        self.input.insert_str(text);
    }

    /// Typing over NULL starts a fresh value.
    fn start_typing(&mut self) {
        if self.is_null {
            self.is_null = false;
            self.input = TextInput::new("");
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> CellEditOutcome {
        let is_ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => return CellEditOutcome::Close,
            KeyCode::Char('n' | 'N') if is_ctrl => {
                if !self.is_nullable {
                    return CellEditOutcome::NotNullable;
                }
                self.is_null = true;
                self.bool_selection = 2;
            }
            _ if self.is_boolean => {
                let n = if self.is_nullable { 3 } else { 2 };
                match key.code {
                    KeyCode::Up | KeyCode::Char('k') => {
                        self.bool_selection = (self.bool_selection + n - 1) % n;
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        self.bool_selection = (self.bool_selection + 1) % n;
                    }
                    _ => {}
                }
            }
            // Back to the value the cell had when the editor opened.
            KeyCode::Char('g' | 'G') if is_ctrl => {
                self.is_null = matches!(self.original, Value::Null);
                self.input = Self::initial_input(&self.original);
            }
            // Backspace takes NULL back: to the original text, or to an empty
            // string when the cell was NULL to begin with.
            KeyCode::Backspace if self.is_null => {
                self.is_null = false;
                self.input = Self::initial_input(&self.original);
            }
            KeyCode::Char(_) if !is_ctrl => {
                self.start_typing();
                self.input.handle_key(key);
            }
            // Moving the caret around must not silently drop the NULL.
            _ if self.is_null => {}
            _ => {
                self.input.handle_key(key);
            }
        }
        CellEditOutcome::Continue
    }
}

#[derive(Clone, Debug)]
pub struct SqlConfirmModalState {
    pub collection: CollectionRef,
    pub sql_query: String,
    pub row_idx: usize,
    /// Cell editor to go back to when the statement is cancelled or fails, so
    /// the typed value is not lost.
    pub return_to: Option<Box<CellEditModalState>>,
}

/// Pick which saved connection to compare the current schema against.
#[derive(Clone, Debug)]
pub struct DiffPickerState {
    /// Names of the other saved connections, in config order.
    pub connections: Vec<String>,
    pub selected: usize,
}

/// Result of comparing this schema against another connection's.
#[derive(Clone, Debug)]
pub struct SchemaDiffState {
    pub against: String,
    pub namespace: String,
    pub diffs: Vec<crate::schema_diff::Difference>,
    /// DDL that would bring the other side in line with this one.
    pub migration: String,
    pub scroll: usize,
}

/// Snapshot of the server's running queries.
#[derive(Clone, Debug)]
pub struct ProcessListState {
    pub result: crate::driver::QueryResult,
    pub selected: usize,
}

impl ProcessListState {
    /// Server-side id of the highlighted row, used to cancel it.
    pub fn selected_pid(&self) -> Option<String> {
        let idx = self
            .result
            .columns
            .iter()
            .position(|c| c.eq_ignore_ascii_case("pid"))?;
        Some(self.result.records.get(self.selected)?.values.get(idx)?.display_str())
    }
}

/// A parsed query plan, shown as a tree over the console.
#[derive(Clone, Debug)]
pub struct ExplainPlanState {
    pub nodes: Vec<crate::explain::PlanNode>,
    /// Index of the costliest node, highlighted as the bottleneck.
    pub hotspot: Option<usize>,
    pub scroll: usize,
}

/// Context menu shown when clicking/selecting an ERD node — a short list of
/// actions to run against that table.
#[derive(Clone, Debug)]
pub struct ErdMenuState {
    pub collection: CollectionRef,
    pub selected: usize,
    /// Screen cell to anchor the menu near (the mouse click position);
    /// `None` = centred (keyboard-triggered).
    pub menu_at: Option<(u16, u16)>,
}

/// Labels for the ERD node context menu, indexed by `ErdMenuState.selected`.
pub const ERD_MENU_OPTIONS: [&str; 4] = [
    "View DDL",
    "Open table (rows)",
    "Edit schema",
    "Delete table",
];

/// What the insert form will send for one column.
#[derive(Clone, Debug)]
pub enum InsertField {
    /// Left out of the statement, so the database applies the column DEFAULT.
    Skip,
    Null,
    Bool(bool),
    Text(TextInput),
}

impl InsertField {
    /// The value as SQL, or `None` when the column is skipped.
    pub fn sql_literal(&self, driver_name: &str) -> Option<String> {
        match self {
            InsertField::Skip => None,
            InsertField::Null => Some("NULL".to_string()),
            // Bare keyword, as in the cell editor: SQLite would store the
            // quoted form as text.
            InsertField::Bool(b) => Some(b.to_string()),
            InsertField::Text(t) => Some(crate::sql::render_text_sql(t, driver_name)),
        }
    }
}

/// What the event loop has to do after the insert form consumed a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InsertRowOutcome {
    Continue,
    Close,
    /// Esc with values filled in: a second Esc discards them.
    ConfirmDiscard,
    /// NULL was requested on a NOT NULL column.
    NotNullable,
}

/// State for the multi-field INSERT-row modal.
#[derive(Clone, Debug)]
pub struct InsertRowModalState {
    pub collection: CollectionRef,
    /// One entry per `column_meta`, same order.
    pub fields: Vec<InsertField>,
    pub column_meta: Vec<ColumnMeta>,
    pub focused_field: usize,
    /// Esc was pressed once with values filled in.
    discard_armed: bool,
}

impl InsertRowModalState {
    /// `column_meta` must not be empty.
    pub fn new(collection: CollectionRef, column_meta: Vec<ColumnMeta>) -> Self {
        Self {
            collection,
            fields: vec![InsertField::Skip; column_meta.len()],
            column_meta,
            focused_field: 0,
            discard_armed: false,
        }
    }

    fn focused_is_boolean(&self) -> bool {
        self.column_meta[self.focused_field]
            .data_type
            .to_uppercase()
            .contains("BOOL")
    }

    fn move_focus(&mut self, back: bool) {
        let n = self.fields.len();
        self.focused_field = (self.focused_field + if back { n - 1 } else { 1 }) % n;
    }

    /// Run `edit` on the focused text, starting a fresh one over skip/NULL.
    /// Text that ends up empty goes back to "skip".
    fn edit_text(&mut self, edit: impl FnOnce(&mut TextInput)) {
        let field = &mut self.fields[self.focused_field];
        if !matches!(field, InsertField::Text(_)) {
            *field = InsertField::Text(TextInput::new(""));
        }
        if let InsertField::Text(input) = field {
            edit(input);
            if input.is_empty() {
                *field = InsertField::Skip;
            }
        }
    }

    pub fn paste(&mut self, text: &str) {
        self.discard_armed = false;
        if !self.focused_is_boolean() {
            self.edit_text(|input| input.insert_str(text));
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> InsertRowOutcome {
        let is_ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Esc {
            let blank = self.fields.iter().all(|f| matches!(f, InsertField::Skip));
            if blank || self.discard_armed {
                return InsertRowOutcome::Close;
            }
            self.discard_armed = true;
            return InsertRowOutcome::ConfirmDiscard;
        }
        self.discard_armed = false;

        let nullable = self.column_meta[self.focused_field].is_nullable;
        let is_boolean = self.focused_is_boolean();
        let field = &mut self.fields[self.focused_field];
        match key.code {
            KeyCode::Tab => self.move_focus(false),
            KeyCode::BackTab => self.move_focus(true),
            KeyCode::Up | KeyCode::Down => {
                let up = key.code == KeyCode::Up;
                match field {
                    // Inside a multi-line value the arrows walk its rows first.
                    InsertField::Text(input) if !input.at_edge_row(up) => {
                        input.handle_key(key);
                    }
                    _ => self.move_focus(up),
                }
            }
            KeyCode::Char('n' | 'N') if is_ctrl => {
                if !nullable {
                    return InsertRowOutcome::NotNullable;
                }
                *field = InsertField::Null;
            }
            KeyCode::Char('g' | 'G') if is_ctrl => *field = InsertField::Skip,
            _ if is_boolean => match key.code {
                KeyCode::Char('t' | 'T') if !is_ctrl => *field = InsertField::Bool(true),
                KeyCode::Char('f' | 'F') if !is_ctrl => *field = InsertField::Bool(false),
                KeyCode::Char(' ') | KeyCode::Right => {
                    *field = match field {
                        InsertField::Skip => InsertField::Bool(true),
                        InsertField::Bool(true) => InsertField::Bool(false),
                        InsertField::Bool(false) if nullable => InsertField::Null,
                        _ => InsertField::Skip,
                    }
                }
                KeyCode::Left => {
                    *field = match field {
                        InsertField::Skip if nullable => InsertField::Null,
                        InsertField::Skip | InsertField::Null => InsertField::Bool(false),
                        InsertField::Bool(false) => InsertField::Bool(true),
                        _ => InsertField::Skip,
                    }
                }
                KeyCode::Backspace | KeyCode::Delete => *field = InsertField::Skip,
                _ => {}
            },
            KeyCode::Backspace if matches!(field, InsertField::Null) => {
                *field = InsertField::Skip;
            }
            // Only typing replaces a NULL or skipped field; caret keys don't.
            KeyCode::Char(_) if !is_ctrl => self.edit_text(|input| {
                input.handle_key(key);
            }),
            _ if matches!(field, InsertField::Text(_)) || key.code == KeyCode::Enter => {
                self.edit_text(|input| {
                    input.handle_key(key);
                })
            }
            _ => {}
        }
        InsertRowOutcome::Continue
    }
}

/// State for the CSV-import modal (`Alt+I` on a table tab). Enter
/// parses the file; a second Enter (once `parsed`) inserts the rows.
#[derive(Clone, Debug)]
pub struct ImportCsvModalState {
    pub path: TextInput,
    pub rows: Vec<Vec<Option<String>>>,
    pub parsed: bool,
}

/// What kind of object to create with the create-object modal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CreateKind {
    Schema,
    Table,
    View,
    Type,
    Function,
}

impl CreateKind {
    pub const ALL: [CreateKind; 5] = [CreateKind::Schema, CreateKind::Table, CreateKind::View, CreateKind::Type, CreateKind::Function];

    pub fn label(self) -> &'static str {
        match self {
            CreateKind::Schema => "schema",
            CreateKind::Table => "table",
            CreateKind::View => "view",
            CreateKind::Type => "data type",
            CreateKind::Function => "function",
        }
    }

    /// Move to the previous/next kind (wraps around).
    pub fn cycle(self, dir: isize) -> CreateKind {
        let idx = Self::ALL.iter().position(|k| *k == self).unwrap_or(0);
        let n = Self::ALL.len() as isize;
        Self::ALL[((idx as isize + dir + n) % n) as usize]
    }
}

/// State for the create-object modal (`a` in the tree). Pick a kind and type
/// a name; Enter generates a CREATE statement shown in the SQL-confirm modal.
/// The `Table` kind is the exception: Enter opens the richer create-table
/// form (`CreateTableModalState`) instead of a one-column stub.
#[derive(Clone, Debug)]
pub struct CreateObjectModalState {
    /// Schema context for the new object (empty for CREATE SCHEMA).
    pub namespace: Namespace,
    pub kind: CreateKind,
    pub name: TextInput,
}

/// State for the create-database modal (`N` on a database node in the tree).
/// Just a name field plus a live SQL preview; Enter executes directly.
#[derive(Clone, Debug)]
pub struct CreateDatabaseModalState {
    pub name: TextInput,
    /// `DriverInfo::name` captured at open time — drives identifier quoting
    /// in the preview and the executed statement.
    pub driver_name: String,
}

impl CreateDatabaseModalState {
    /// The statement as it would execute right now, `None` while the name is
    /// blank (the preview shows a placeholder instead).
    pub fn sql_preview(&self) -> Option<String> {
        crate::sql::build_create_database_sql(&self.name, &self.driver_name)
    }
}

/// One editable column row in the create-table form.
#[derive(Clone, Debug)]
pub struct CreateTableColumn {
    pub name: TextInput,
    /// Index into `crate::sql::type_choices_for(driver_name)`.
    pub type_idx: usize,
    /// Length buffer — only rendered for sized types (VARCHAR, nvarchar, ...).
    pub len: TextInput,
    pub nullable: bool,
    pub primary_key: bool,
    /// Raw DEFAULT expression; empty means no DEFAULT clause.
    pub default: TextInput,
}

/// State for the create-table form modal. A flat grid of cells: row 0 is the
/// table-name field, rows 1..=columns.len() are column rows with cells
/// name / type / length / nullable / pk / default (length only exists for
/// sized types).
#[derive(Clone, Debug)]
pub struct CreateTableModalState {
    pub namespace: Namespace,
    /// `DriverInfo::name` captured at open time — drives the type list and
    /// identifier quoting.
    pub driver_name: String,
    pub table_name: TextInput,
    pub columns: Vec<CreateTableColumn>,
    /// 0 = table name field; 1..=columns.len() = that column row.
    pub focus_row: usize,
    /// Cell within a column row: 0 name, 1 type, 2 length, 3 nullable,
    /// 4 primary key, 5 default. Always 0 on the table-name row.
    pub focus_col: usize,
}

impl CreateTableModalState {
    pub fn new(namespace: Namespace, driver_name: String, table_name: String) -> Self {
        Self {
            namespace,
            driver_name,
            table_name: table_name.into(),
            columns: vec![CreateTableColumn {
                name: TextInput::default(),
                type_idx: 0,
                len: TextInput::new("255"),
                nullable: true,
                primary_key: false,
                default: TextInput::default(),
            }],
            focus_row: 0,
            focus_col: 0,
        }
    }

    /// Type list for this driver (constant per driver name).
    pub fn types(&self) -> &'static [crate::sql::TypeChoice] {
        crate::sql::type_choices_for(&self.driver_name)
    }

    /// Cell order of a row, skipping the length cell for unsized types.
    fn cell_order(&self, row: usize) -> &'static [usize] {
        const NAME_ONLY: &[usize] = &[0];
        const UNSIZED: &[usize] = &[0, 1, 3, 4, 5];
        const SIZED: &[usize] = &[0, 1, 2, 3, 4, 5];
        if row == 0 {
            return NAME_ONLY;
        }
        let sized = self
            .columns
            .get(row - 1)
            .map(|c| self.types()[c.type_idx].sized)
            .unwrap_or(false);
        if sized { SIZED } else { UNSIZED }
    }

    /// Clamp `focus_col` onto the current row's cell order (used after row
    /// moves / type cycles that add or remove the length cell). Falls back to
    /// the nearest earlier cell so landing on a now-hidden length cell moves
    /// to the type cell, not somewhere random.
    fn clamp_focus_col(&mut self) {
        let order = self.cell_order(self.focus_row);
        if !order.contains(&self.focus_col) {
            self.focus_col = order
                .iter()
                .copied()
                .filter(|c| *c < self.focus_col)
                .last()
                .unwrap_or(0);
        }
    }

    /// Tab: advance through every editable cell, wrapping around.
    pub fn next_cell(&mut self) {
        let order = self.cell_order(self.focus_row);
        let pos = order.iter().position(|c| *c == self.focus_col).unwrap_or(0);
        if pos + 1 < order.len() {
            self.focus_col = order[pos + 1];
        } else if self.focus_row < self.columns.len() {
            self.focus_row += 1;
            self.focus_col = 0;
        } else {
            self.focus_row = 0;
            self.focus_col = 0;
        }
    }

    /// Shift+Tab: the reverse of `next_cell`.
    pub fn prev_cell(&mut self) {
        let order = self.cell_order(self.focus_row);
        let pos = order.iter().position(|c| *c == self.focus_col).unwrap_or(0);
        if pos > 0 {
            self.focus_col = order[pos - 1];
        } else if self.focus_row > 0 {
            self.focus_row -= 1;
            let order = self.cell_order(self.focus_row);
            self.focus_col = *order.last().unwrap_or(&0);
        } else {
            self.focus_row = self.columns.len();
            self.focus_col = 0;
        }
    }

    /// ↑/↓: move a whole row, keeping the cell column where possible.
    pub fn move_row(&mut self, dir: isize) {
        let next = (self.focus_row as isize + dir).clamp(0, self.columns.len() as isize);
        self.focus_row = next as usize;
        self.clamp_focus_col();
    }

    /// ←/→ on the type cell cycles the column's type.
    pub fn cycle_type(&mut self, dir: isize) {
        if self.focus_row == 0 || self.focus_col != 1 {
            return;
        }
        let n = self.types().len() as isize;
        let col = &mut self.columns[self.focus_row - 1];
        col.type_idx = ((col.type_idx as isize + dir + n) % n) as usize;
    }

    /// Ctrl+A: insert a fresh column after the focused row (or at the end
    /// when the table-name field is focused) and move to it.
    pub fn add_column(&mut self) {
        let at = if self.focus_row == 0 {
            self.columns.len()
        } else {
            self.focus_row.min(self.columns.len())
        };
        self.columns.insert(
            at,
            CreateTableColumn {
                name: TextInput::default(),
                type_idx: 0,
                len: TextInput::new("255"),
                nullable: true,
                primary_key: false,
                default: TextInput::default(),
            },
        );
        self.focus_row = at + 1;
        self.focus_col = 0;
    }

    /// Ctrl+D: drop the focused column row. The last remaining row stays —
    /// a table without columns is not submittable anyway.
    pub fn remove_column(&mut self) {
        if self.focus_row == 0 || self.columns.len() <= 1 {
            return;
        }
        self.columns.remove(self.focus_row - 1);
        if self.focus_row > self.columns.len() {
            self.focus_row = self.columns.len();
        }
        self.clamp_focus_col();
    }

    /// Alt+↑/↓: reorder the focused column row.
    pub fn reorder_column(&mut self, dir: isize) {
        if self.focus_row == 0 {
            return;
        }
        let idx = self.focus_row - 1;
        let target = idx as isize + dir;
        if target < 0 || target as usize >= self.columns.len() {
            return;
        }
        self.columns.swap(idx, target as usize);
        self.focus_row = target as usize + 1;
    }

    /// Space on the nullable / pk cells flips them.
    pub fn toggle_flag_cell(&mut self) {
        if self.focus_row == 0 {
            return;
        }
        let col = &mut self.columns[self.focus_row - 1];
        match self.focus_col {
            3 => col.nullable = !col.nullable,
            4 => col.primary_key = !col.primary_key,
            _ => {}
        }
    }

    /// The text buffer of the focused cell, if it is a free-text cell
    /// (table name, column name, length, default).
    pub fn focused_buffer_mut(&mut self) -> Option<&mut TextInput> {
        if self.focus_row == 0 {
            return Some(&mut self.table_name);
        }
        let col = self.columns.get_mut(self.focus_row - 1)?;
        match self.focus_col {
            0 => Some(&mut col.name),
            2 => Some(&mut col.len),
            5 => Some(&mut col.default),
            _ => None,
        }
    }

    /// The CREATE statement as it would execute right now — `None` while the
    /// form is incomplete (the preview shows a placeholder instead).
    pub fn sql_preview(&self) -> Option<String> {
        let types = self.types();
        let cols: Vec<crate::sql::NewColumn> = self
            .columns
            .iter()
            .map(|c| crate::sql::NewColumn {
                name: c.name.text(),
                type_sql: crate::sql::render_type_sql(&types[c.type_idx], &c.len),
                nullable: c.nullable,
                primary_key: c.primary_key,
                default: c.default.text(),
            })
            .collect();
        crate::sql::build_create_table_sql(
            &self.namespace,
            &self.table_name,
            &cols,
            &self.driver_name,
        )
    }
}

/// A schema-edit text input in progress.
#[derive(Clone, Debug)]
pub enum SchemaInput {
    /// Adding a column: stage 0 = typing the name, stage 1 = the type.
    AddColumn { name: TextInput, ty: TextInput, stage: usize },
    /// Renaming the table — typing the new name.
    RenameTable { value: TextInput },
    /// Changing a column's type — typing the new type.
    ChangeType { column: String, value: TextInput },
}

/// State for the schema-edit modal (`e` on a table in the tree). Builds an
/// ALTER TABLE from a small set of operations: drop column, add column,
/// rename table, change column type.
#[derive(Clone, Debug)]
pub struct SchemaEditModalState {
    pub collection: CollectionRef,
    pub columns: Vec<ColumnMeta>,
    pub selected: usize,
    pub drop_cols: Vec<String>,
    pub add_cols: Vec<(String, String)>,
    pub type_changes: Vec<(String, String)>,
    pub rename_table: Option<String>,
    pub input: Option<SchemaInput>,
}

/// Kind of object in the object-search results — drives the icon and how
/// Enter opens it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchKind {
    Table,
    View,
    Routine,
    Sequence,
}

/// State for the global object-search overlay (`Ctrl+T`). `results` holds
/// every object across all namespaces (fetched once when the overlay opens);
/// the visible list is filtered by `query` client-side.
#[derive(Clone, Debug)]
pub struct ObjectSearchState {
    pub query: TextInput,
    pub results: Vec<(CollectionRef, SearchKind)>,
    pub selected: usize,
}

impl ObjectSearchState {
    /// Objects matching the query, case-insensitively, on `schema.name`.
    pub fn matches(&self) -> Vec<&(CollectionRef, SearchKind)> {
        let query = self.query.to_lowercase();
        self.results
            .iter()
            .filter(|(r, _)| {
                format!("{}.{}", r.namespace.0, r.name)
                    .to_lowercase()
                    .contains(&query)
            })
            .collect()
    }
}

#[derive(Clone, Debug)]
pub enum TreeNodeKind {
    Database(Namespace),
    Table(CollectionRef, Option<u64>, Option<u64>), // (ref, est. rows, est. size bytes)
    View(CollectionRef),
    Routine(CollectionRef),
    Sequence(CollectionRef),
    /// A non-selectable divider that groups the objects under a schema
    /// ("Tables", "Views", ...). Grouping without another level of expanding
    /// keeps everything one keypress away while still being scannable.
    Section(&'static str, usize),
}

impl TreeNodeKind {
    /// Section headers are labels, not destinations: navigation skips them so
    /// arrow keys never land on a row that cannot be opened.
    pub fn is_selectable(&self) -> bool {
        !matches!(self, TreeNodeKind::Section(..))
    }

    /// Schema this node belongs to; `None` for a section divider.
    pub fn namespace(&self) -> Option<&Namespace> {
        match self {
            TreeNodeKind::Database(ns) => Some(ns),
            TreeNodeKind::Table(c, _, _)
            | TreeNodeKind::View(c)
            | TreeNodeKind::Routine(c)
            | TreeNodeKind::Sequence(c) => Some(&c.namespace),
            TreeNodeKind::Section(..) => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct TreeNode {
    pub kind: TreeNodeKind,
    pub is_expanded: bool,
    pub is_loading: bool,
}

#[derive(Clone, Debug)]
pub enum WorkspaceTab {
    Table(DataTab),
    Console(QueryConsole),
    Erd(ErdTab),
}

impl WorkspaceTab {
    pub fn title(&self) -> String {
        match self {
            WorkspaceTab::Table(t) => t.collection.name.clone(),
            WorkspaceTab::Console(c) => c.title.clone(),
            WorkspaceTab::Erd(e) => format!("ERD: {}", e.namespace.0),
        }
    }
}

#[derive(Clone, Debug)]
pub struct DataTab {
    pub collection: CollectionRef,
    pub page: RecordPage,
    pub selected_row: usize,
    pub selected_col: usize,
    pub scroll_offset_x: usize,
    /// Column metadata (nullable, type, PK, etc.) parallel to `page.columns`.
    /// Populated when the tab is opened or its page is refreshed. Used by the
    /// cell-edit modal to know whether the user can set the cell to NULL.
    /// Empty for tabs opened before this field existed or for query-console
    /// tabs that don't bind to a single table.
    pub column_meta: Vec<ColumnMeta>,
    /// Foreign keys of this table, kept so a cell can jump to the row it
    /// references (`f`). Same source as `column_meta`.
    pub foreign_keys: Vec<crate::driver::ForeignKeyMeta>,
    /// Active client-side sort (column index into `page.columns`) + direction.
    /// `None` = natural order.
    /// Active sort keys in priority order: the first decides, later ones only
    /// break ties. Empty = natural order.
    pub sort_keys: Vec<(usize, SortDir)>,
    /// Active server-side row filter — drives the WHERE/filter clause the
    /// driver's `records()` builds. `None` = no filter, the original
    /// unconditional `SELECT *` behavior. Survives pagination (`n`/`p`) and
    /// manual refresh, unlike the old client-side filter it replaces.
    pub row_filter: Option<RowFilter>,
    /// The filter modal (`/` or Ctrl+F) while it's open — `None` otherwise.
    pub filter_modal: Option<FilterModalState>,
    /// `true` for views (may be read-only / not updatable). Disables the
    /// cell-edit / insert / delete shortcuts so the UI never offers an
    /// operation that would fail at the DB (or silently mutate base rows).
    pub read_only: bool,
    /// Grid inner area from the last draw — maps a mouse click to a cell.
    pub grid_hit_area: Option<Rect>,
    /// `(x start, width)` in terminal cells of each visible column, computed
    /// at draw time with the same Layout the Table widget uses, so mouse
    /// hit-testing (click selection and separator drags) matches the actual
    /// rendered widths exactly.
    pub grid_col_rects: Vec<(u16, u16)>,
    /// Per-column width overrides (absolute column index → terminal cells),
    /// set by `<` / `>` or Alt+dragging a header separator. Session-only
    /// in-memory state — nothing is written to the config file. Columns
    /// absent here render at [`COL_WIDTH_DEFAULT`].
    pub col_widths: std::collections::HashMap<usize, u16>,
    /// `true` while the selected row is shown expanded (one column per line),
    /// which is the only readable way to look at a very wide table.
    pub row_detail: bool,
    /// First column shown in the row-detail panel (it scrolls independently
    /// of the grid).
    pub row_detail_scroll: usize,
    /// Free-text search across every cell. Unlike `filter` (which is a
    /// column expression and hides rows) this only highlights matches and
    /// jumps between them, so the row set never changes underneath you.
    pub search_query: String,
    /// `true` while the user is typing a search term in the footer.
    pub search_editing: bool,
    pub search_buffer: TextInput,
}

/// Rendered width of a grid column when the user hasn't resized it.
pub const COL_WIDTH_DEFAULT: u16 = 16;
/// Narrowest a column can go — below this even a short header clips away.
pub const COL_WIDTH_MIN: u16 = 4;
/// Widest a column can go — past this one column eats the whole pane.
pub const COL_WIDTH_MAX: u16 = 64;
/// Step the `<` / `>` keys grow or shrink a column by.
pub const COL_WIDTH_STEP: u16 = 4;

/// Rendered width of a grid column: the user's override when one exists.
pub fn col_width(tab: &DataTab, col: usize) -> u16 {
    tab.col_widths
        .get(&col)
        .copied()
        .unwrap_or(COL_WIDTH_DEFAULT)
}

/// Grow (`delta` > 0) or shrink a column's rendered width, clamped to
/// [`COL_WIDTH_MIN`]..=[`COL_WIDTH_MAX`]. Returns the new width. Landing
/// back on the default clears the override, so the map stays small.
pub fn resize_col_width(tab: &mut DataTab, col: usize, delta: i32) -> u16 {
    let cur = i32::from(col_width(tab, col));
    let new = (cur + delta).clamp(i32::from(COL_WIDTH_MIN), i32::from(COL_WIDTH_MAX)) as u16;
    set_col_width(tab, col, new);
    new
}

/// Set a column's width directly (mouse drag reports an absolute target).
/// Storing the default removes the override instead.
pub fn set_col_width(tab: &mut DataTab, col: usize, width: u16) {
    let width = width.clamp(COL_WIDTH_MIN, COL_WIDTH_MAX);
    if width == COL_WIDTH_DEFAULT {
        tab.col_widths.remove(&col);
    } else {
        tab.col_widths.insert(col, width);
    }
}

/// How many columns starting at `offset` fit in `inner_w` cells, given each
/// column's width and the 1-cell gap the Table widget puts between columns.
/// Always at least one — an over-wide first column is clipped, never dropped.
fn fitting_columns(widths: &[u16], offset: usize, inner_w: u16) -> usize {
    let mut used = 0u16;
    let mut n = 0usize;
    for w in widths.iter().skip(offset) {
        let need = if n == 0 { *w } else { w.saturating_add(1) };
        if n > 0 && used.saturating_add(need) > inner_w {
            break;
        }
        used = used.saturating_add(need);
        n += 1;
    }
    n.max(1)
}

impl DataTab {
    /// Show `page`. Some drivers learn the column names from the rows, so a
    /// page without rows arrives without columns; the headers (and the filter
    /// form, which lists them) must not vanish with it. The selection stays
    /// inside the new page.
    pub fn set_page(&mut self, mut page: RecordPage) {
        if page.columns.is_empty() {
            page.columns = if self.page.columns.is_empty() {
                self.column_meta.iter().map(|c| c.name.clone()).collect()
            } else {
                std::mem::take(&mut self.page.columns)
            };
        }
        self.selected_row = self.selected_row.min(page.records.len().saturating_sub(1));
        self.page = page;
    }
}

/// Rows of `tab` as they are actually displayed: the client-side sort
/// applied on top of whatever page the server already sent (filtering now
/// happens server-side, before rows are ever loaded — see `row_filter`).
/// Row *references* are returned so `page.records` keeps its natural order
/// for pagination.
///
/// Every place that maps a `selected_row` back to a record must go through
/// this, or the selection silently points at the wrong row whenever a sort
/// is active.
pub fn visible_records(tab: &DataTab) -> Vec<&Record> {
    let mut rows: Vec<&Record> = tab.page.records.iter().collect();
    if !tab.sort_keys.is_empty() {
        // Stable so equal rows keep the order the server sent them in.
        rows.sort_by(|a, b| compare_by_keys(a, b, &tab.sort_keys));
    }
    rows
}

/// Does a cell contain `query`? Case-insensitive, on the displayed text so
/// what the user searches for is what they can see.
pub fn cell_matches_search(value: &Value, query: &str) -> bool {
    if query.is_empty() {
        return false;
    }
    value
        .display_str()
        .to_lowercase()
        .contains(&query.to_lowercase())
}

/// `(row, col)` of every cell matching the active search, in display order.
pub fn search_matches(tab: &DataTab) -> Vec<(usize, usize)> {
    if tab.search_query.is_empty() {
        return Vec::new();
    }
    visible_records(tab)
        .iter()
        .enumerate()
        .flat_map(|(r, rec)| {
            rec.values
                .iter()
                .enumerate()
                .filter(|(_, v)| cell_matches_search(v, &tab.search_query))
                .map(move |(c, _)| (r, c))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Sort direction for the data grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortDir {
    Asc,
    Desc,
}

/// Human-readable byte size (KB / MB / GB).
pub fn format_size(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;
    if bytes >= GB {
        format!("{:.1} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.1} KB", bytes as f64 / KB as f64)
    } else {
        format!("{bytes} B")
    }
}

/// Which field of the filter modal has focus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterModalField {
    Column,
    Operator,
    Value,
}

/// State of the server-side filter modal (`/` or Ctrl+F) while it's open.
/// `columns` and `operators` are snapshotted when the modal opens, so the
/// picker lists never change out from under the user mid-edit.
#[derive(Clone, Debug)]
pub struct FilterModalState {
    pub columns: Vec<String>,
    pub operators: Vec<FilterOp>,
    pub field: FilterModalField,
    pub column_idx: usize,
    pub op_idx: usize,
    pub value: TextInput,
}

/// Build filter-modal state for `tab`, seeded from the driver's supported
/// `operators` and — when `tab.row_filter` is already active — pre-selecting
/// its column/operator/value so reopening the modal to tweak a filter shows
/// the current selection instead of a blank form.
///
/// `None` when `operators` is empty (the driver has no server-side filter
/// support for this connection): the caller toasts instead of opening an
/// empty modal.
pub fn build_filter_modal(operators: &'static [FilterOp], tab: &DataTab) -> Option<FilterModalState> {
    if operators.is_empty() {
        return None;
    }
    let columns = tab.page.columns.clone();
    let (column_idx, op_idx, value) = match &tab.row_filter {
        Some(f) => (
            columns.iter().position(|c| c == &f.column).unwrap_or(0),
            operators.iter().position(|o| *o == f.op).unwrap_or(0),
            f.value.clone(),
        ),
        None => (0, 0, String::new()),
    };
    Some(FilterModalState {
        columns,
        operators: operators.to_vec(),
        field: FilterModalField::Column,
        column_idx,
        op_idx,
        value: value.into(),
    })
}

#[derive(Clone, Debug)]
pub struct ExplorerState {
    pub focused_pane: FocusedPane,
    pub namespaces: Vec<Namespace>,
    pub tables: std::collections::HashMap<String, Vec<Collection>>,
    /// Non-table objects per namespace (views / routines / sequences), loaded
    /// lazily when a database node is expanded.
    pub views: std::collections::HashMap<String, Vec<Collection>>,
    pub routines: std::collections::HashMap<String, Vec<Collection>>,
    pub sequences: std::collections::HashMap<String, Vec<Collection>>,
    /// Column names per `ns.table` — feeds the console autocomplete.
    pub column_cache: std::collections::HashMap<String, Vec<String>>,
    pub tree_nodes: Vec<TreeNode>,
    pub selected_tree_index: usize,
    /// First tree-node row currently visible in the tree pane. Adjusted on
    /// every draw so `selected_tree_index` stays in view when the list is
    /// taller than the viewport.
    pub tree_scroll: usize,
    /// Tree-pane inner area from the last draw — maps a mouse click to a node.
    pub tree_hit_area: Option<Rect>,

    // Right Workspace Tabs (Tables & Query Consoles)
    pub tabs: Vec<WorkspaceTab>,
    pub active_tab_index: usize,

    // Modals
    pub ddl_popup: Option<(CollectionRef, String, u16)>,
    /// Rect of the DDL popup as last painted, used to dismiss it on a click
    /// outside the popup. Only meaningful while `ddl_popup` is `Some`.
    pub ddl_popup_area: Option<Rect>,
    pub export_modal: Option<ExportModalState>,
    pub cell_edit_modal: Option<CellEditModalState>,
    pub sql_confirm_modal: Option<SqlConfirmModalState>,
    pub insert_row_modal: Option<InsertRowModalState>,
    pub object_search: Option<ObjectSearchState>,
    pub import_csv_modal: Option<ImportCsvModalState>,
    pub schema_edit_modal: Option<SchemaEditModalState>,
    pub create_object_modal: Option<CreateObjectModalState>,
    /// Create-database modal (`N` on a database node in the tree).
    pub create_db_modal: Option<CreateDatabaseModalState>,
    /// Create-table form modal (from the create-object modal's Table kind).
    pub create_table_modal: Option<CreateTableModalState>,
    /// Explorer tree folded away to give the workspace the full width.
    pub tree_collapsed: bool,
    pub erd_menu: Option<ErdMenuState>,
    /// Same context menu, but opened from the explorer tree (`Ctrl+O` on a
    /// table node) instead of the ERD canvas.
    pub tree_menu: Option<ErdMenuState>,
    /// Query-plan overlay (`Ctrl+P` in a console).
    pub explain_plan: Option<ExplainPlanState>,
    /// Running-query monitor (`Ctrl+K`).
    pub process_list: Option<ProcessListState>,
    /// Schema-diff flow (`Alt+D`): first a connection picker, then the result.
    pub diff_picker: Option<DiffPickerState>,
    pub schema_diff: Option<SchemaDiffState>,
    /// Rect of the ERD context menu as last painted — lets a mouse click pick
    /// the item under the cursor.
    pub erd_menu_area: Option<Rect>,
    /// Painted rect of the tree context menu, for mouse hit-testing.
    pub tree_menu_area: Option<Rect>,
    pub driver_capabilities: crate::driver::Capabilities,
    /// X start of each workspace tab (terminal columns), recorded at draw
    /// time so a mouse click maps to the right tab.
    pub tab_starts: Vec<u16>,
    /// Area of the tab header row from the last draw.
    pub tab_bar_area: Option<Rect>,
}

impl ExplorerState {
    pub fn new(namespaces: Vec<Namespace>, driver_capabilities: crate::driver::Capabilities) -> Self {
        let mut tree_nodes = Vec::new();
        for ns in &namespaces {
            tree_nodes.push(TreeNode {
                kind: TreeNodeKind::Database(ns.clone()),
                is_expanded: false,
                is_loading: false,
            });
        }

        Self {
            focused_pane: FocusedPane::Tree,
            namespaces,
            tables: std::collections::HashMap::new(),
            views: std::collections::HashMap::new(),
            routines: std::collections::HashMap::new(),
            sequences: std::collections::HashMap::new(),
            column_cache: std::collections::HashMap::new(),
            tree_nodes,
            selected_tree_index: 0,
            tree_scroll: 0,
            tree_hit_area: None,
            tabs: Vec::new(),
            active_tab_index: 0,
            ddl_popup: None,
            ddl_popup_area: None,
            export_modal: None,
            cell_edit_modal: None,
            sql_confirm_modal: None,
            insert_row_modal: None,
            object_search: None,
            import_csv_modal: None,
            schema_edit_modal: None,
            create_object_modal: None,
            create_db_modal: None,
            create_table_modal: None,
            tree_collapsed: false,
            erd_menu: None,
            tree_menu: None,
            erd_menu_area: None,
            tree_menu_area: None,
            explain_plan: None,
            process_list: None,
            diff_picker: None,
            schema_diff: None,
            driver_capabilities,
            tab_starts: Vec::new(),
            tab_bar_area: None,
        }
    }

    /// Give the tree focus, revealing it first if it was folded away.
    ///
    /// Focus must never land on a pane that is not drawn — the keys would go
    /// somewhere the user cannot see.
    pub fn focus_tree(&mut self) {
        self.tree_collapsed = false;
        self.focused_pane = FocusedPane::Tree;
    }

    /// Next selectable row from `from` in `dir` (+1 / -1), skipping section
    /// dividers. Returns `from` when there is nothing selectable that way, so
    /// the selection never lands on a label or runs off the list.
    pub fn next_selectable(&self, from: usize, dir: isize) -> usize {
        let n = self.tree_nodes.len();
        if n == 0 {
            return 0;
        }
        let mut i = from as isize;
        loop {
            i += dir;
            if i < 0 || i as usize >= n {
                return from;
            }
            if self.tree_nodes[i as usize].kind.is_selectable() {
                return i as usize;
            }
        }
    }

    /// Nearest selectable row at or after `from`, used after a rebuild or a
    /// click so the selection is never parked on a divider.
    pub fn snap_to_selectable(&self, from: usize) -> usize {
        if self
            .tree_nodes
            .get(from)
            .map(|n| n.kind.is_selectable())
            .unwrap_or(false)
        {
            return from;
        }
        let forward = self.next_selectable(from, 1);
        if forward != from {
            return forward;
        }
        self.next_selectable(from, -1)
    }

    pub fn rebuild_tree_nodes(&mut self) {
        let mut nodes = Vec::new();
        for ns in &self.namespaces {
            let is_expanded = self
                .tree_nodes
                .iter()
                .find(|n| match &n.kind {
                    TreeNodeKind::Database(d) => d == ns,
                    _ => false,
                })
                .map(|n| n.is_expanded)
                .unwrap_or(false);

            nodes.push(TreeNode {
                kind: TreeNodeKind::Database(ns.clone()),
                is_expanded,
                is_loading: false,
            });

            if is_expanded {
                let tables = self.tables.get(&ns.0).map(|v| v.len()).unwrap_or(0);
                if tables > 0 {
                    nodes.push(TreeNode {
                        kind: TreeNodeKind::Section("Tables", tables),
                        is_expanded: false,
                        is_loading: false,
                    });
                }
                if let Some(tbls) = self.tables.get(&ns.0) {
                    for tbl in tbls {
                        nodes.push(TreeNode {
                            kind: TreeNodeKind::Table(
                                CollectionRef {
                                    namespace: ns.clone(),
                                    name: tbl.name.clone(),
                                },
                                tbl.estimated_row_count,
                                tbl.estimated_size_bytes,
                            ),
                            is_expanded: false,
                            is_loading: false,
                        });
                    }
                }
                let push_objects = |nodes: &mut Vec<TreeNode>, list: &[Collection], kind: fn(CollectionRef) -> TreeNodeKind| {
                    for obj in list {
                        nodes.push(TreeNode {
                            kind: kind(CollectionRef {
                                namespace: ns.clone(),
                                name: obj.name.clone(),
                            }),
                            is_expanded: false,
                            is_loading: false,
                        });
                    }
                };
                // Each group is announced by a divider only when it has
                // members, so an empty section never costs a row.
                let section = |nodes: &mut Vec<TreeNode>, label: &'static str, n: usize| {
                    if n > 0 {
                        nodes.push(TreeNode {
                            kind: TreeNodeKind::Section(label, n),
                            is_expanded: false,
                            is_loading: false,
                        });
                    }
                };
                if let Some(views) = self.views.get(&ns.0) {
                    section(&mut nodes, "Views", views.len());
                    push_objects(&mut nodes, views, TreeNodeKind::View);
                }
                if let Some(routines) = self.routines.get(&ns.0) {
                    section(&mut nodes, "Routines", routines.len());
                    push_objects(&mut nodes, routines, TreeNodeKind::Routine);
                }
                if let Some(seqs) = self.sequences.get(&ns.0) {
                    section(&mut nodes, "Sequences", seqs.len());
                    push_objects(&mut nodes, seqs, TreeNodeKind::Sequence);
                }
            }
        }
        self.tree_nodes = nodes;
        if self.selected_tree_index >= self.tree_nodes.len() {
            self.selected_tree_index = self.tree_nodes.len().saturating_sub(1);
        }
    }

    pub fn selected_node(&self) -> Option<&TreeNode> {
        self.tree_nodes.get(self.selected_tree_index)
    }

    /// A form or dialog is open and owns the keyboard, so workspace shortcuts
    /// must not fire for keys typed into it.
    pub fn modal_owns_keys(&self) -> bool {
        self.export_modal.is_some()
            || self.cell_edit_modal.is_some()
            || self.insert_row_modal.is_some()
            || self.sql_confirm_modal.is_some()
            || self.object_search.is_some()
            || self.import_csv_modal.is_some()
            || self.schema_edit_modal.is_some()
            || self.create_object_modal.is_some()
            || self.create_db_modal.is_some()
            || self.create_table_modal.is_some()
    }

    /// A text field is waiting for input outside the console editor, so pasted
    /// text has somewhere to go. Anywhere else its letters would be taken for
    /// shortcuts.
    pub fn text_field_active(&self) -> bool {
        if let Some(schema) = &self.schema_edit_modal {
            return schema.input.is_some();
        }
        self.modal_owns_keys()
            || match self.active_tab() {
                Some(WorkspaceTab::Table(t)) => t.search_editing || t.filter_modal.is_some(),
                Some(WorkspaceTab::Console(c)) => c.search_editing || c.popup.is_some(),
                _ => false,
            }
    }

    pub fn active_tab(&self) -> Option<&WorkspaceTab> {
        self.tabs.get(self.active_tab_index)
    }

    pub fn active_tab_mut(&mut self) -> Option<&mut WorkspaceTab> {
        self.tabs.get_mut(self.active_tab_index)
    }
}

pub fn render_explorer(
    f: &mut Frame,
    area: Rect,
    state: &mut ExplorerState,
    theme: &Theme,
) {
    // The console is the centre of gravity, so the tree can be folded away to
    // give it the full width (Ctrl+B).
    let tree_w = if state.tree_collapsed { 0 } else { 32 };
    let main_chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Length(tree_w), // Explorer tree width
            Constraint::Min(48),        // Workspace / Table grid
        ])
        .split(area);

    if !state.tree_collapsed {
        render_tree(f, main_chunks[0], state, theme);
    } else {
        state.tree_hit_area = None;
    }
    render_workspace(f, main_chunks[1], state, theme);

    if let Some((cref, ddl, scroll)) = state.ddl_popup.clone() {
        state.ddl_popup_area = Some(render_ddl_popup(f, area, &cref, &ddl, scroll, theme));
    }

    if let Some(export_modal) = &state.export_modal {
        render_export_modal(f, area, export_modal, theme);
    }

    if let Some(WorkspaceTab::Table(tab)) = state.active_tab()
        && let Some(filter_modal) = &tab.filter_modal
    {
        render_filter_modal(f, area, filter_modal, theme);
    }

    if let Some(edit_modal) = &mut state.cell_edit_modal {
        render_cell_edit_modal(f, area, edit_modal, theme);
    }

    if let Some(insert_modal) = &mut state.insert_row_modal {
        render_insert_row_modal(f, area, insert_modal, theme);
    }

    if let Some(confirm_modal) = &state.sql_confirm_modal {
        render_sql_confirm_modal(f, area, confirm_modal, theme);
    }

    if let Some(search) = &state.object_search {
        render_object_search(f, area, search, theme);
    }

    if let Some(import) = &state.import_csv_modal {
        render_import_csv_modal(f, area, import, theme);
    }

    if let Some(schema) = &state.schema_edit_modal {
        render_schema_edit_modal(f, area, schema, theme);
    }

    if let Some(create) = &state.create_object_modal {
        render_create_object_modal(f, area, create, theme);
    }

    if let Some(create_db) = &state.create_db_modal {
        render_create_database_modal(f, area, create_db, theme);
    }

    if let Some(create_table) = &state.create_table_modal {
        render_create_table_modal(f, area, create_table, theme);
    }

    // Cloned so the popup rect can be recorded back into `state` (the hit
    // area a mouse click tests against) while rendering.
    // Row detail rides on the active tab rather than a modal field: the data
    // is already in the tab, so there is nothing to keep in sync.
    if let Some(WorkspaceTab::Table(tab)) = state.active_tab()
        && tab.row_detail
    {
        render_row_detail(f, area, tab, theme);
    }

    if let Some(picker) = &state.diff_picker {
        render_diff_picker(f, area, picker, theme);
    }

    if let Some(diff) = &state.schema_diff {
        render_schema_diff(f, area, diff, theme);
    }

    if let Some(procs) = &state.process_list {
        render_process_list(f, area, procs, theme);
    }

    if let Some(plan) = &state.explain_plan {
        render_explain_plan(f, area, plan, theme);
    }

    if let Some(menu) = state.erd_menu.clone() {
        let rect = erd_menu_rect(area, &menu);
        state.erd_menu_area = Some(rect);
        render_erd_menu(f, rect, &menu, theme);
    } else {
        state.erd_menu_area = None;
    }

    if let Some(menu) = state.tree_menu.clone() {
        let rect = erd_menu_rect(area, &menu);
        state.tree_menu_area = Some(rect);
        render_erd_menu(f, rect, &menu, theme);
    } else {
        state.tree_menu_area = None;
    }
}

/// Lines the row-detail popup shows at once: the 20-row popup minus its two
/// border rows and the hint line. Key handlers nudge the scroll window with
/// this estimate; the renderer re-clamps it against the real height, so a
/// small terminal cannot strand the highlight off screen.
pub const DETAIL_WINDOW: usize = 17;

/// Keep the row-detail scroll window following the column selection: moving
/// down past the window pushes it forward, moving up above it pulls it back.
pub fn follow_detail_scroll(selected: usize, scroll: usize) -> usize {
    if selected < scroll {
        selected
    } else if selected >= scroll + DETAIL_WINDOW {
        selected + 1 - DETAIL_WINDOW
    } else {
        scroll
    }
}

/// One row shown vertically — `column : value` per line — which is the only
/// readable way to inspect a table too wide to fit on screen.
fn render_row_detail(f: &mut Frame, area: Rect, tab: &DataTab, theme: &Theme) {
    let rows = visible_records(tab);
    let Some(record) = rows.get(tab.selected_row) else {
        return;
    };
    // Key markers come from the table's own metadata; a query result has no
    // such shape, which is why the shared renderer takes them as a closure.
    let flag = |col: &str| {
        tab.column_meta
            .iter()
            .find(|m| m.name == col)
            .map(|m| {
                if m.is_primary_key {
                    "🔑"
                } else if m.is_foreign_key {
                    "🔗"
                } else {
                    "  "
                }
            })
            .unwrap_or("  ")
    };
    render_record_detail(
        f,
        area,
        &format!(
            " {} — row {}/{} ",
            tab.collection.name,
            tab.selected_row + 1,
            rows.len()
        ),
        &tab.page.columns,
        record,
        tab.selected_col,
        tab.row_detail_scroll,
        &flag,
        theme,
    );
}

/// One record laid out vertically, one column per line — the readable way to
/// inspect a wide row. Shared by the table grid and the query console, which
/// differ only in their title and whether they can mark key columns.
#[allow(clippy::too_many_arguments)]
pub fn render_record_detail(
    f: &mut Frame,
    area: Rect,
    title: &str,
    columns: &[String],
    record: &crate::driver::Record,
    selected_col: usize,
    scroll: usize,
    flag: &dyn Fn(&str) -> &'static str,
    theme: &Theme,
) {
    let width = 72.min(area.width.saturating_sub(4));
    let height = 20.min(area.height.saturating_sub(2));
    let popup_area = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };
    f.render_widget(Clear, popup_area);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.accent())
        .style(theme.panel())
        .title(title.to_string());
    let inner = block.inner(popup_area);
    f.render_widget(block, popup_area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(inner);

    // Align the values into a column so long tables stay scannable.
    let name_w = columns
        .iter()
        .map(|c| c.chars().count())
        .max()
        .unwrap_or(8)
        .min(24);

    let visible = chunks[0].height as usize;
    // The key handlers estimate the window height (DETAIL_WINDOW); on a small
    // terminal the popup is shorter, so re-clamp here against the real height
    // to keep the selected column on screen.
    let scroll = if selected_col < scroll {
        selected_col
    } else if visible > 0 && selected_col >= scroll + visible {
        selected_col + 1 - visible
    } else {
        scroll
    };
    let mut lines = Vec::new();
    for (i, col) in columns.iter().enumerate().skip(scroll).take(visible) {
        let value = record
            .values
            .get(i)
            .map(|v| v.display_str())
            .unwrap_or_default();
        let is_sel = i == selected_col;
        lines.push(Line::from(vec![
            Span::styled(format!("{} ", flag(col)), theme.dim()),
            Span::styled(
                format!("{:<name_w$} : ", col.chars().take(name_w).collect::<String>()),
                if is_sel { theme.accent() } else { theme.dim() },
            ),
            Span::styled(
                value,
                if is_sel {
                    theme.selected()
                } else {
                    theme.base()
                },
            ),
        ]));
    }
    f.render_widget(Paragraph::new(lines), chunks[0]);

    let more = columns.len().saturating_sub(scroll + visible);
    let hint = if more > 0 {
        format!(" y copy · Y row · ↑/↓ column ({more} more) · ←/→ row · v/Esc close ")
    } else {
        " y copy · Y row · ↑/↓ column · ←/→ row · v/Esc close ".to_string()
    };
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(hint, theme.dim()))),
        chunks[1],
    );
}

/// Choose the connection to diff against.
fn render_diff_picker(f: &mut Frame, area: Rect, picker: &DiffPickerState, theme: &Theme) {
    let width = 56.min(area.width.saturating_sub(4));
    let height = (picker.connections.len() as u16 + 4).min(area.height.saturating_sub(2));
    let popup_area = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };
    f.render_widget(Clear, popup_area);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.accent())
        .style(theme.panel())
        .title(" Compare schema against ");
    let inner = block.inner(popup_area);
    f.render_widget(block, popup_area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(inner);

    let mut lines = Vec::new();
    if picker.connections.is_empty() {
        lines.push(Line::from(Span::styled(
            "  no other saved connection to compare with",
            theme.dim(),
        )));
    }
    for (i, name) in picker.connections.iter().enumerate() {
        let is_sel = i == picker.selected;
        lines.push(Line::from(vec![
            Span::styled(if is_sel { "▶ " } else { "  " }, theme.accent()),
            Span::styled(
                name.clone(),
                if is_sel { theme.selected() } else { theme.base() },
            ),
        ]));
    }
    f.render_widget(Paragraph::new(lines), chunks[0]);
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(
            " ↑/↓ select · Enter compare · Esc cancel ",
            theme.dim(),
        ))),
        chunks[1],
    );
}

/// The differences, plus the migration DDL they imply.
fn render_schema_diff(f: &mut Frame, area: Rect, diff: &SchemaDiffState, theme: &Theme) {
    let width = 96.min(area.width.saturating_sub(4));
    let height = 22.min(area.height.saturating_sub(2));
    let popup_area = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };
    f.render_widget(Clear, popup_area);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.accent())
        .style(theme.panel())
        .title(format!(
            " Schema diff: {} vs {} ({} differences) ",
            diff.namespace,
            diff.against,
            diff.diffs.len()
        ));
    let inner = block.inner(popup_area);
    f.render_widget(block, popup_area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(inner);

    let visible = chunks[0].height as usize;
    let mut lines = Vec::new();
    if diff.diffs.is_empty() {
        lines.push(Line::from(Span::styled(
            "  schemas are identical",
            theme.success(),
        )));
    }
    for d in diff.diffs.iter().skip(diff.scroll).take(visible) {
        let text = d.describe();
        // Colour by direction so drift reads at a glance.
        let style = match text.chars().next() {
            Some('-') => theme.error(),
            Some('+') => theme.warning(),
            _ => theme.base(),
        };
        lines.push(Line::from(Span::styled(format!("  {text}"), style)));
    }
    f.render_widget(Paragraph::new(lines), chunks[0]);

    let more = diff.diffs.len().saturating_sub(diff.scroll + visible);
    let hint = if more > 0 {
        format!(" ↑/↓ scroll ({more} more) · y copy migration SQL · Esc close ")
    } else {
        " ↑/↓ scroll · y copy migration SQL · Esc close ".to_string()
    };
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(hint, theme.dim()))),
        chunks[1],
    );
}

/// Running queries, one per line, with the longest-running highlighted.
fn render_process_list(f: &mut Frame, area: Rect, procs: &ProcessListState, theme: &Theme) {
    let width = 100.min(area.width.saturating_sub(4));
    let height = 20.min(area.height.saturating_sub(2));
    let popup_area = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };
    f.render_widget(Clear, popup_area);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.accent())
        .style(theme.panel())
        .title(format!(
            " Running Queries ({}) ",
            procs.result.records.len()
        ));
    let inner = block.inner(popup_area);
    f.render_widget(block, popup_area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(inner);

    if procs.result.records.is_empty() {
        f.render_widget(
            Paragraph::new(Span::styled(
                "  nothing running right now",
                theme.dim(),
            )),
            chunks[0],
        );
    } else {
        let col = |name: &str| {
            procs
                .result
                .columns
                .iter()
                .position(|c| c.eq_ignore_ascii_case(name))
        };
        let (pid_i, user_i, secs_i, query_i) =
            (col("pid"), col("user"), col("seconds"), col("query"));

        let visible = chunks[0].height as usize;
        let start = procs.selected.saturating_sub(visible / 2);
        let mut lines = Vec::new();
        for (i, rec) in procs
            .result
            .records
            .iter()
            .enumerate()
            .skip(start)
            .take(visible)
        {
            let get = |idx: Option<usize>| {
                idx.and_then(|i| rec.values.get(i))
                    .map(|v| v.display_str())
                    .unwrap_or_default()
            };
            let secs = get(secs_i);
            // A query running for a while is the one worth looking at.
            let is_slow = secs.parse::<f64>().map(|s| s >= 5.0).unwrap_or(false);
            let is_sel = i == procs.selected;
            let style = if is_sel {
                theme.selected()
            } else if is_slow {
                theme.warning()
            } else {
                theme.base()
            };
            let query = get(query_i).replace(['\n', '\r'], " ");
            lines.push(Line::from(vec![
                Span::styled(if is_sel { "▶ " } else { "  " }, theme.accent()),
                Span::styled(format!("{:>8} ", get(pid_i)), theme.dim()),
                Span::styled(format!("{:>5}s ", secs), if is_slow { theme.warning() } else { theme.dim() }),
                Span::styled(format!("{:<12} ", get(user_i)), theme.dim()),
                Span::styled(query, style),
            ]));
        }
        f.render_widget(Paragraph::new(lines), chunks[0]);
    }

    f.render_widget(
        Paragraph::new(Line::from(Span::styled(
            " ↑/↓ select · x cancel query · r refresh · Esc close ",
            theme.dim(),
        ))),
        chunks[1],
    );
}

/// The query plan as an indented tree.
///
/// Plans are deep and narrow, so an indented tree with box-drawing connectors
/// reads far better in a terminal than a box-and-arrow graph would — and the
/// costliest node is coloured so the bottleneck is the first thing seen.
fn render_explain_plan(f: &mut Frame, area: Rect, plan: &ExplainPlanState, theme: &Theme) {
    let width = 96.min(area.width.saturating_sub(4));
    let height = 22.min(area.height.saturating_sub(2));
    let popup_area = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };
    f.render_widget(Clear, popup_area);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.accent())
        .style(theme.panel())
        .title(format!(" Query Plan ({} steps) ", plan.nodes.len()));
    let inner = block.inner(popup_area);
    f.render_widget(block, popup_area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(inner);

    let visible = chunks[0].height as usize;
    let mut lines = Vec::new();
    for (i, node) in plan
        .nodes
        .iter()
        .enumerate()
        .skip(plan.scroll)
        .take(visible)
    {
        // Last child of its depth gets the closing connector.
        let is_last = plan
            .nodes
            .iter()
            .skip(i + 1)
            .take_while(|n| n.depth >= node.depth)
            .all(|n| n.depth > node.depth);
        let connector = if node.depth == 0 {
            String::new()
        } else {
            format!("{}{}", "  ".repeat(node.depth - 1), if is_last { "└─ " } else { "├─ " })
        };

        let is_hot = plan.hotspot == Some(i);
        let label_style = if is_hot {
            theme.error().add_modifier(Modifier::BOLD)
        } else if node.cost.is_some() || node.rows.is_some() {
            theme.base()
        } else {
            // Detail lines ("Filter: ...") are context, not plan steps.
            theme.dim()
        };

        let mut spans = vec![
            Span::styled(connector, theme.dim()),
            Span::styled(node.label.clone(), label_style),
        ];
        let mut meta = String::new();
        if let Some(c) = node.cost {
            meta.push_str(&format!("  cost {c:.2}"));
        }
        if let Some(r) = node.rows {
            meta.push_str(&format!("  rows {r:.0}"));
        }
        if is_hot {
            meta.push_str("  ← hotspot");
        }
        if !meta.is_empty() {
            spans.push(Span::styled(
                meta,
                if is_hot { theme.error() } else { theme.dim() },
            ));
        }
        lines.push(Line::from(spans));
    }
    f.render_widget(Paragraph::new(lines), chunks[0]);

    let more = plan.nodes.len().saturating_sub(plan.scroll + visible);
    let hint = if more > 0 {
        format!(" ↑/↓ scroll ({more} more) · Esc close ")
    } else {
        " ↑/↓ scroll · Esc close ".to_string()
    };
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(hint, theme.dim()))),
        chunks[1],
    );
}

/// Where the ERD context menu is painted: anchored near the click (clamped
/// on-screen), or centred when it was opened from the keyboard.
pub fn erd_menu_rect(area: Rect, menu: &ErdMenuState) -> Rect {
    let width = 30.min(area.width.saturating_sub(4));
    let height = (ERD_MENU_OPTIONS.len() as u16 + 2).min(area.height.saturating_sub(2));
    match menu.menu_at {
        Some((mx, my)) => {
            let max_x = area.x + area.width.saturating_sub(width);
            let max_y = area.y + area.height.saturating_sub(height);
            let x = mx.saturating_sub(2).clamp(area.x, max_x);
            let y = my.saturating_sub(1).clamp(area.y, max_y);
            Rect { x, y, width, height }
        }
        None => Rect {
            x: area.x + (area.width.saturating_sub(width)) / 2,
            y: area.y + (area.height.saturating_sub(height)) / 2,
            width,
            height,
        },
    }
}

/// Small context menu for an ERD node (View DDL / Open rows / Edit schema /
/// Delete table). `Enter` or a mouse click runs the highlighted action
/// (handled in the event loop / mouse handler); `Esc` closes.
fn render_erd_menu(f: &mut Frame, popup_area: Rect, menu: &ErdMenuState, theme: &Theme) {
    let options = ERD_MENU_OPTIONS;
    f.render_widget(Clear, popup_area);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.accent())
        .style(theme.panel())
        .title(format!(" {} ", menu.collection.name));
    let inner = block.inner(popup_area);
    f.render_widget(block, popup_area);

    let mut lines = Vec::new();
    for (i, label) in options.iter().enumerate() {
        let is_sel = i == menu.selected;
        let style = if is_sel {
            theme.selected()
        } else {
            theme.base()
        };
        lines.push(Line::from(vec![
            Span::styled(if is_sel { "▶ " } else { "  " }, theme.accent()),
            Span::styled(*label, style),
        ]));
    }
    f.render_widget(Paragraph::new(lines), inner);
}

/// Overlay for creating a schema / table / view / type / function.
fn render_create_object_modal(
    f: &mut Frame,
    area: Rect,
    modal: &CreateObjectModalState,
    theme: &Theme,
) {
    let width = 56.min(area.width.saturating_sub(4));
    let height = 10.min(area.height.saturating_sub(2));
    let popup_area = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };
    f.render_widget(Clear, popup_area);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.accent())
        .style(theme.panel())
        .title(" Create Object ");
    let inner = block.inner(popup_area);
    f.render_widget(block, popup_area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .margin(1)
        .constraints([Constraint::Length(1), Constraint::Length(1), Constraint::Length(1)])
        .split(inner);

    // Kind picker.
    let mut kind_line = String::new();
    for (i, k) in CreateKind::ALL.iter().enumerate() {
        let mark = if *k == modal.kind { "▶" } else { " " };
        kind_line.push_str(&format!(" {mark}{} ", k.label()));
        if i < CreateKind::ALL.len() - 1 {
            kind_line.push('|');
        }
    }
    f.render_widget(
        Paragraph::new(Span::styled(kind_line, theme.accent())),
        chunks[0],
    );

    let mut name_line = Line::from(vec![
        Span::styled(
            format!("name> "),
            theme.accent().add_modifier(Modifier::BOLD),
        ),
    ]);
    name_line.spans.extend(
        modal
            .name
            .line_spans((inner.width as usize).saturating_sub(8), theme.base()),
    );
    f.render_widget(Paragraph::new(name_line), chunks[1]);

    let hint = Line::from(Span::styled(
        " ←/→ or ↑/↓ pick kind · type name · Enter review · Esc cancel",
        theme.dim(),
    ));
    f.render_widget(Paragraph::new(hint).alignment(Alignment::Center), chunks[2]);
}

/// Small overlay for creating a database: a name field with a live preview
/// of the `CREATE DATABASE` statement it will run.
fn render_create_database_modal(
    f: &mut Frame,
    area: Rect,
    modal: &CreateDatabaseModalState,
    theme: &Theme,
) {
    let width = 56.min(area.width.saturating_sub(4));
    let height = 9.min(area.height.saturating_sub(2));
    let popup_area = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };
    f.render_widget(Clear, popup_area);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.accent())
        .style(theme.panel())
        .title(" Create Database ");
    let inner = block.inner(popup_area);
    f.render_widget(block, popup_area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .margin(1)
        .constraints([
            Constraint::Length(1), // name input
            Constraint::Length(3), // SQL preview box
            Constraint::Length(1), // hints
        ])
        .split(inner);

    let mut name_line = Line::from(vec![
        Span::styled(
            "name> ",
            theme.accent().add_modifier(Modifier::BOLD),
        ),
    ]);
    name_line.spans.extend(
        modal
            .name
            .line_spans((inner.width as usize).saturating_sub(8), theme.base()),
    );
    f.render_widget(Paragraph::new(name_line), chunks[0]);

    let preview = modal
        .sql_preview()
        .unwrap_or_else(|| "-- enter a database name".to_string());
    let preview_style = if modal.sql_preview().is_some() {
        theme.base()
    } else {
        theme.dim()
    };
    let sql_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.border());
    let sql_inner = sql_block.inner(chunks[1]);
    f.render_widget(sql_block, chunks[1]);
    f.render_widget(Paragraph::new(preview).style(preview_style), sql_inner);

    let hint = Line::from(Span::styled(
        " type name · Enter create · Esc cancel",
        theme.dim(),
    ));
    f.render_widget(Paragraph::new(hint).alignment(Alignment::Center), chunks[2]);
}

/// Form overlay for creating a table: table-name field, one editable row per
/// column (name / type / length / nullable / pk / default) and a live SQL
/// preview. Key routing lives in `app.rs`; Enter executes in the event loop.
fn render_create_table_modal(
    f: &mut Frame,
    area: Rect,
    modal: &CreateTableModalState,
    theme: &Theme,
) {
    let width = 84.min(area.width.saturating_sub(4));
    // name + header + up to 12 column rows + preview (4) + 2 hint lines,
    // inside a border and a one-cell margin.
    let visible_cols: usize = modal.columns.len().min(12);
    let body_height: u16 = 1 + 1 + visible_cols as u16 + 4 + 2;
    let height = (body_height + 4).min(area.height.saturating_sub(2));
    let popup_area = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };
    f.render_widget(Clear, popup_area);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.accent())
        .style(theme.panel())
        .title(format!(" Create Table in {} ", modal.namespace.0));
    let inner = block.inner(popup_area);
    f.render_widget(block, popup_area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .margin(1)
        .constraints([
            Constraint::Length(1),               // table name
            Constraint::Length(1),               // column header
            Constraint::Min(1),                  // column rows
            Constraint::Length(4),               // SQL preview box
            Constraint::Length(2),               // hints
        ])
        .split(inner);

    // Table name field.
    let name_style = if modal.focus_row == 0 {
        theme.base().add_modifier(Modifier::BOLD)
    } else {
        theme.base()
    };
    let mut name_spans = vec![
        Span::styled(
            "table> ",
            theme.accent().add_modifier(Modifier::BOLD),
        ),
    ];
    if modal.focus_row == 0 {
        name_spans.extend(
            modal
                .table_name
                .line_spans((inner.width as usize).saturating_sub(9), name_style),
        );
    } else {
        name_spans.push(Span::styled(modal.table_name.text(), name_style));
    }
    f.render_widget(Paragraph::new(Line::from(name_spans)), chunks[0]);

    let header = Line::from(Span::styled(
        format!(
            "  {:<18}{:<20}{:<11}{:<8}{}",
            "column", "type", "nullable", "pk", "default"
        ),
        theme.dim(),
    ));
    f.render_widget(Paragraph::new(header), chunks[1]);

    // Follow-scroll so the focused row stays visible (same approach as the
    // schema-edit modal).
    let visible = (chunks[2].height as usize).max(1);
    let focused_idx = modal.focus_row.saturating_sub(1);
    let start = focused_idx.saturating_sub(visible / 2);
    let end = (start + visible).min(modal.columns.len());
    let start = end.saturating_sub(visible);

    let types = modal.types();
    let mut lines = Vec::new();
    for i in start..end {
        let row = i + 1;
        let col = &modal.columns[i];
        let on_row = modal.focus_row == row;
        let cell = |idx: usize, text: String, active: Style| -> Span {
            if on_row && modal.focus_col == idx {
                Span::styled(text, active.add_modifier(Modifier::BOLD | Modifier::UNDERLINED))
            } else {
                Span::styled(text, theme.base())
            }
        };
        let marker = if on_row { "▶" } else { " " };
        // A text cell under edit: the caret instead of the plain value,
        // padded to the column's width.
        let editing = |prefix: String, input: &TextInput, suffix: &str, width: usize| {
            let style = theme.accent().add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
            let room = width.saturating_sub(prefix.chars().count() + suffix.len() + 1);
            let mut spans = vec![Span::styled(prefix, style)];
            spans.extend(input.line_spans(room, style));
            spans.push(Span::styled(suffix.to_string(), style));
            let used: usize = spans.iter().map(Span::width).sum();
            spans.push(Span::raw(" ".repeat(width.saturating_sub(used))));
            spans
        };
        let mut spans = vec![Span::styled(format!("{marker} "), theme.accent())];

        if on_row && modal.focus_col == 0 {
            spans.extend(editing(String::new(), &col.name, "", 18));
        } else {
            spans.push(cell(0, format!("{:<18}", col.name.text()), theme.accent()));
        }

        let type_sql = crate::sql::render_type_sql(&types[col.type_idx], &col.len);
        if on_row && modal.focus_col == 2 {
            let prefix = format!("{}(", types[col.type_idx].label);
            spans.extend(editing(prefix, &col.len, ")", 20));
        } else if on_row && modal.focus_col == 1 {
            spans.push(cell(1, format!("{:<20}", format!("‹{type_sql}›")), theme.accent()));
        } else {
            spans.push(cell(1, format!("{type_sql:<20}"), theme.accent()));
        }

        let nullable_txt = format!("{:<11}", if col.nullable { "[x] null" } else { "[ ] not null" });
        let pk_txt = format!("{:<8}", if col.primary_key { "[x] pk" } else { "[ ] pk" });
        spans.push(cell(3, nullable_txt, theme.warning()));
        spans.push(cell(4, pk_txt, theme.warning()));

        if on_row && modal.focus_col == 5 {
            let width = (chunks[2].width as usize).saturating_sub(59);
            spans.extend(editing(String::new(), &col.default, "", width));
        } else {
            spans.push(cell(5, col.default.text(), theme.accent()));
        }
        lines.push(Line::from(spans));
    }
    f.render_widget(Paragraph::new(lines), chunks[2]);

    let preview = modal
        .sql_preview()
        .unwrap_or_else(|| "-- table name + every column needs a name".to_string());
    let preview_style = if modal.sql_preview().is_some() {
        theme.base()
    } else {
        theme.dim()
    };
    let sql_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.border())
        .title(" SQL ");
    let sql_inner = sql_block.inner(chunks[3]);
    f.render_widget(sql_block, chunks[3]);
    f.render_widget(
        Paragraph::new(preview)
            .style(preview_style)
            .wrap(ratatui::widgets::Wrap { trim: false }),
        sql_inner,
    );

    let hint1 = Line::from(Span::styled(
        " Tab/Shift+Tab cell · ↑/↓ row · ←/→ cycle type · Space toggle null/pk",
        theme.dim(),
    ));
    let hint2 = Line::from(vec![
        Span::styled(" Ctrl+A add · Ctrl+D drop · Alt+↑/↓ move · ", theme.dim()),
        Span::styled("Enter create", theme.accent().add_modifier(Modifier::BOLD)),
        Span::styled(" · Esc cancel", theme.dim()),
    ]);
    let hint_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Length(1)])
        .split(chunks[4]);
    f.render_widget(Paragraph::new(hint1).alignment(Alignment::Center), hint_chunks[0]);
    f.render_widget(Paragraph::new(hint2).alignment(Alignment::Center), hint_chunks[1]);
}

/// Overlay for editing a table's schema (build an ALTER TABLE).
fn render_schema_edit_modal(
    f: &mut Frame,
    area: Rect,
    modal: &SchemaEditModalState,
    theme: &Theme,
) {
    let width = 64.min(area.width.saturating_sub(4));
    let height = 20.min(area.height.saturating_sub(2));
    let popup_area = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };
    f.render_widget(Clear, popup_area);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.accent())
        .style(theme.panel())
        .title(format!(
            " Edit Schema: {}.{} ",
            modal.collection.namespace.0, modal.collection.name
        ));
    let inner = block.inner(popup_area);
    f.render_widget(block, popup_area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .margin(1)
        .constraints([Constraint::Min(1), Constraint::Length(2)])
        .split(inner);

    // Follow-scroll: keep the selected column in view when the column list is
    // taller than the modal (same approach as the tree pane).
    let visible = (chunks[0].height as usize).max(1);
    let sel = modal.selected.min(modal.columns.len().saturating_sub(1));
    let start = sel.saturating_sub(visible / 2);
    let end = (start + visible).min(modal.columns.len() + modal.add_cols.len());

    let mut lines = Vec::new();
    for i in start..end {
        if i < modal.columns.len() {
            let col = &modal.columns[i];
            let dropped = modal.drop_cols.contains(&col.name);
            let is_sel = i == sel;
            let marker = if dropped {
                "✗"
            } else if is_sel {
                "▶"
            } else {
                " "
            };
            let style = if dropped {
                theme.dim()
            } else if is_sel {
                theme.selected()
            } else {
                theme.base()
            };
            let pk = if col.is_primary_key { " PK" } else { "" };
            let type_change = modal
                .type_changes
                .iter()
                .find(|(c, _)| c == &col.name)
                .map(|(_, t)| format!(" → {t}"))
                .unwrap_or_default();
            lines.push(Line::from(Span::styled(
                format!(
                    " {marker} {} {}{type_change}{pk}",
                    col.name, col.data_type
                ),
                style,
            )));
        } else {
            let j = i - modal.columns.len();
            if let Some((name, ty)) = modal.add_cols.get(j) {
                lines.push(Line::from(Span::styled(
                    format!(" + +{name} {ty}"),
                    theme.success(),
                )));
            }
        }
    }
    f.render_widget(Paragraph::new(lines), chunks[0]);

    let hint = if let Some(input) = &modal.input {
        let (prompt, value) = match input {
            SchemaInput::AddColumn { name, stage: 0, .. } => ("add column name> ".to_string(), name),
            SchemaInput::AddColumn { name, ty, .. } => (format!("add column {name} type> "), ty),
            SchemaInput::RenameTable { value } => ("rename table to> ".to_string(), value),
            SchemaInput::ChangeType { column, value } => {
                (format!("change type of {column} to> "), value)
            }
        };
        let room = (chunks[1].width as usize).saturating_sub(prompt.chars().count());
        let mut spans = vec![Span::styled(prompt, theme.dim())];
        spans.extend(value.line_spans(room.max(1), theme.base()));
        Line::from(spans)
    } else {
        let rename = modal
            .rename_table
            .as_ref()
            .map(|n| format!(" · rename→{n}"))
            .unwrap_or_default();
        Line::from(Span::styled(
            format!(" ↑/↓ nav · d drop · a add · c type · r rename{rename} · Enter apply · Esc close"),
            theme.dim(),
        ))
    };
    f.render_widget(Paragraph::new(hint).alignment(Alignment::Center), chunks[1]);
}

/// Centered overlay for CSV import: path input + preview of parsed rows.
fn render_import_csv_modal(f: &mut Frame, area: Rect, modal: &ImportCsvModalState, theme: &Theme) {
    let width = 72.min(area.width.saturating_sub(4));
    let height = 18.min(area.height.saturating_sub(2));
    let popup_area = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };
    f.render_widget(Clear, popup_area);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.accent())
        .style(theme.panel())
        .title(" Import CSV ");
    let inner = block.inner(popup_area);
    f.render_widget(block, popup_area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .margin(1)
        .constraints([
            Constraint::Length(1), // path
            Constraint::Length(1), // status
            Constraint::Min(1),    // preview
            Constraint::Length(1), // hint
        ])
        .split(inner);

    let mut path_line = Line::from(vec![
        Span::styled("file> ", theme.accent().add_modifier(Modifier::BOLD)),
    ]);
    path_line.spans.extend(
        modal
            .path
            .line_spans((inner.width as usize).saturating_sub(8), theme.base()),
    );
    f.render_widget(Paragraph::new(path_line), chunks[0]);

    if modal.parsed {
        let status = format!("{} rows, {} columns", modal.rows.len().saturating_sub(1), modal.rows.first().map(|r| r.len()).unwrap_or(0));
        f.render_widget(Paragraph::new(Span::styled(status, theme.dim())), chunks[1]);

        // Preview up to 5 data rows (skip header).
        let mut lines = Vec::new();
        for row in modal.rows.iter().skip(1).take(5) {
            lines.push(Line::from(Span::styled(
                row.iter()
                    .map(|v| v.as_deref().unwrap_or("NULL").replace('\n', "⏎"))
                    .collect::<Vec<_>>()
                    .join(" | "),
                theme.base(),
            )));
        }
        f.render_widget(Paragraph::new(lines), chunks[2]);
    } else {
        f.render_widget(Paragraph::new(Span::styled("(press Enter to read the file)", theme.dim())), chunks[1]);
    }

    let hint = Line::from(vec![
        Span::styled("[Enter] ", theme.accent()),
        Span::styled(if modal.parsed { "Insert rows  " } else { "Read file  " }, theme.base()),
        Span::styled("[Esc] Cancel", theme.dim()),
    ]);
    f.render_widget(Paragraph::new(hint).alignment(Alignment::Center), chunks[3]);
}

/// Centered overlay for the object search (`Ctrl+T`): a text input at the
/// top, live-filtered list of matching objects below. `Enter` opens the
/// highlighted object (handled in the event loop).
fn render_object_search(f: &mut Frame, area: Rect, state: &ObjectSearchState, theme: &Theme) {
    let width = 60.min(area.width.saturating_sub(4));
    let height = 18.min(area.height.saturating_sub(2));
    let popup_area = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };
    f.render_widget(Clear, popup_area);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.accent())
        .style(theme.panel())
        .title(" Search Objects (Ctrl+T) ");
    let inner = block.inner(popup_area);
    f.render_widget(block, popup_area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .margin(1)
        .constraints([
            Constraint::Length(1), // input
            Constraint::Length(1), // match count
            Constraint::Min(1),    // list
            Constraint::Length(1), // footer
        ])
        .split(inner);

    let mut input_line = Line::from(vec![
        Span::styled("> ", theme.accent().add_modifier(Modifier::BOLD)),
    ]);
    input_line.spans.extend(
        state
            .query
            .line_spans((inner.width as usize).saturating_sub(4), theme.base()),
    );
    f.render_widget(Paragraph::new(input_line), chunks[0]);

    let filtered = state.matches();

    let match_line = Line::from(Span::styled(
        format!("{} match(es) | ↑/↓ navigate · Enter open · Esc cancel", filtered.len()),
        theme.dim(),
    ));
    f.render_widget(Paragraph::new(match_line), chunks[1]);

    let mut lines = Vec::new();
    let max_rows = (inner.height.saturating_sub(4)) as usize;
    let sel = state.selected.min(filtered.len().saturating_sub(1));
    let start = sel.saturating_sub(max_rows / 2);
    for (i, (r, kind)) in filtered.iter().skip(start).take(max_rows).enumerate() {
        let is_sel = start + i == sel;
        let style = if is_sel {
            theme.selected()
        } else {
            theme.base()
        };
        let icon = match kind {
            SearchKind::Table => "📄",
            SearchKind::View => "👁️",
            SearchKind::Routine => "⚙️",
            SearchKind::Sequence => "🔢",
        };
        lines.push(Line::from(vec![
            Span::styled(if is_sel { "▶ " } else { "  " }, theme.accent()),
            Span::styled(format!("{} {}.{}", icon, r.namespace.0, r.name), style),
        ]));
    }
    f.render_widget(Paragraph::new(lines), chunks[2]);

    let footer = Line::from(vec![
        Span::styled("[↑/↓] Navigate  ", theme.dim()),
        Span::styled("[Enter] Open  ", theme.accent()),
        Span::styled("[Esc] Cancel", theme.dim()),
    ]);
    f.render_widget(Paragraph::new(footer).alignment(Alignment::Center), chunks[3]);
}

fn render_tree(f: &mut Frame, area: Rect, state: &mut ExplorerState, theme: &Theme) {
    let is_focused = state.focused_pane == FocusedPane::Tree;
    let border_style = if is_focused { theme.accent() } else { theme.border() };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(border_style)
        .style(theme.base())
        .title(" Databases ");

    let inner = block.inner(area);
    f.render_widget(block, area);
    state.tree_hit_area = Some(inner);

    if state.tree_nodes.is_empty() {
        let p = Paragraph::new(Span::styled("No databases found", theme.dim()))
            .alignment(Alignment::Center);
        f.render_widget(p, inner);
        return;
    }

    // Follow-scroll: the tree can be taller than the pane. We know the
    // viewport height here, so lazily nudge `tree_scroll` so the selected
    // row stays visible after every navigation / expansion. This is
    // idempotent, so drawing every frame is harmless.
    let visible = inner.height as usize;
    let len = state.tree_nodes.len();
    let sel = state.selected_tree_index;
    if state.tree_scroll > sel {
        state.tree_scroll = sel;
    }
    let max_scroll = len.saturating_sub(visible);
    if state.tree_scroll > max_scroll {
        state.tree_scroll = max_scroll;
    }
    if sel >= state.tree_scroll.saturating_add(visible) {
        state.tree_scroll = sel.saturating_add(1).saturating_sub(visible);
    }

    let end = (state.tree_scroll + visible).min(len);
    let mut lines = Vec::new();
    for i in state.tree_scroll..end {
        let node = &state.tree_nodes[i];
        // The selection stays marked even when the tree loses focus — opening a
        // table moves focus to the workspace, and losing your place in the
        // list at that moment is disorienting. Focus only changes how loud the
        // marker is.
        let is_sel = i == sel;
        let sel_style = if is_focused {
            theme.selected()
        } else {
            theme.selected_inactive()
        };
        let line = match &node.kind {
            // A rule that names the group and how many are in it, so the list
            // stays scannable without another level of expanding.
            TreeNodeKind::Section(label, count) => {
                let head = format!("  {label} ({count}) ");
                let rule_w = (area.width as usize)
                    .saturating_sub(head.chars().count() + 3);
                Line::from(vec![
                    Span::styled(head, theme.accent().add_modifier(Modifier::BOLD)),
                    Span::styled("─".repeat(rule_w), theme.dim()),
                ])
            }
            TreeNodeKind::Database(ns) => {
                let prefix = if node.is_loading {
                    "⏳ "
                } else if node.is_expanded {
                    "▼ "
                } else {
                    "▶ "
                };
                let style = if is_sel {
                    sel_style.add_modifier(Modifier::BOLD)
                } else {
                    theme.base().add_modifier(Modifier::BOLD)
                };
                Line::from(vec![
                    Span::styled(prefix, theme.accent()),
                    Span::styled(format!("📁 {}", ns.0), style),
                ])
            }
            TreeNodeKind::Table(cref, _count, size) => {
                // Size is the only metadata shown in the tree — no fallback
                // to the row count (that estimate is less useful and the pane
                // is narrow).
                let meta = if let Some(s) = size {
                    format!(" (~{})", format_size(*s))
                } else {
                    String::new()
                };
                let style = if is_sel { sel_style } else { theme.base() };
                Line::from(vec![
                    Span::styled("   📄 ", theme.dim()),
                    Span::styled(&cref.name, style),
                    Span::styled(meta, theme.dim()),
                ])
            }
            TreeNodeKind::View(cref) => {
                let style = if is_sel { sel_style } else { theme.base() };
                Line::from(vec![
                    Span::styled("   👁️ ", theme.dim()),
                    Span::styled(&cref.name, style),
                ])
            }
            TreeNodeKind::Routine(cref) => {
                let style = if is_sel { sel_style } else { theme.base() };
                Line::from(vec![
                    Span::styled("   ⚙️ ", theme.dim()),
                    Span::styled(&cref.name, style),
                ])
            }
            TreeNodeKind::Sequence(cref) => {
                let style = if is_sel { sel_style } else { theme.base() };
                Line::from(vec![
                    Span::styled("   🔢 ", theme.dim()),
                    Span::styled(&cref.name, style),
                ])
            }
        };
        lines.push(line);
    }

    let p = Paragraph::new(lines);
    f.render_widget(p, inner);
}

fn render_workspace(f: &mut Frame, area: Rect, state: &mut ExplorerState, theme: &Theme) {
    let is_focused = state.focused_pane == FocusedPane::Workspace;
    let border_style = if is_focused { theme.accent() } else { theme.border() };

    if state.tabs.is_empty() {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(border_style)
            .style(theme.base())
            .title(" Workspace ");

        let text = vec![
            Line::from(Span::styled("No tab opened in workspace", theme.dim())),
            Line::from(Span::styled(
                "Select a table and press [Enter], or press [c] to open a new SQL Console",
                theme.accent(),
            )),
        ];
        let p = Paragraph::new(text)
            .block(block)
            .alignment(Alignment::Center);
        f.render_widget(p, area);
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2), // Tabs Header
            Constraint::Min(10),   // Active Tab Body (Grid or Console)
            Constraint::Length(1), // Footer info
        ])
        .split(area);

    // 1. Tab headers — record each tab's x-start so a click can switch tabs.
    let mut tab_spans = Vec::new();
    let mut tab_starts = Vec::new();
    let mut x = chunks[0].x;
    for (i, tab) in state.tabs.iter().enumerate() {
        let is_active = i == state.active_tab_index;
        let style = if is_active {
            theme.accent().add_modifier(Modifier::BOLD | Modifier::REVERSED)
        } else {
            theme.dim()
        };
        let icon = match tab {
            WorkspaceTab::Table(_) => "📄",
            WorkspaceTab::Console(_) => "⚡",
            WorkspaceTab::Erd(_) => "🗺️",
        };
        let label = format!(" [ {icon} {} ] ", tab.title());
        tab_starts.push(x);
        x = x.saturating_add(unicode_width::UnicodeWidthStr::width(label.as_str()) as u16 + 1);
        tab_spans.push(Span::styled(label, style));
        tab_spans.push(Span::raw(" "));
    }
    state.tab_starts = tab_starts;
    state.tab_bar_area = Some(chunks[0]);
    f.render_widget(Paragraph::new(Line::from(tab_spans)), chunks[0]);

    // 2. Active Tab Body
    if let Some(tab) = state.active_tab_mut() {
        match tab {
            WorkspaceTab::Table(data_tab) => {
                render_grid(f, chunks[1], data_tab, is_focused, theme);

                // 3. Pagination Footer. While the user is typing a search, the
                // footer becomes the search input line (filtering now opens
                // its own modal instead of taking over the footer).
                let p = if data_tab.search_editing {
                    let mut spans = vec![Span::styled("[search] ", theme.accent())];
                    spans.extend(data_tab.search_buffer.line_spans(30, theme.accent()));
                    spans.push(Span::styled("  [Enter] find  [Esc] cancel", theme.accent()));
                    Paragraph::new(Line::from(spans))
                } else {
                    let total_str = data_tab
                        .page
                        .total_records
                        .map(|t| format!(" of {} total", t))
                        .unwrap_or_default();
                    // The filter is applied server-side, so every loaded row
                    // already matches it — no local count to show, just what
                    // the active filter is.
                    let filter_badge = data_tab.row_filter.as_ref().map(|f| {
                        if f.op.needs_value() {
                            format!(" | filter: {} {} {}", f.column, f.op.label(), f.value)
                        } else {
                            format!(" | filter: {} {}", f.column, f.op.label())
                        }
                    });
                    let ro = if data_tab.read_only { " [read-only view]" } else { "" };
                    // Name the whole sort stack (primary first) so a
                    // multi-column sort is readable at a glance. Truncated
                    // to keep the footer on one line.
                    let sort_badge = if data_tab.sort_keys.is_empty() {
                        String::new()
                    } else {
                        let stack = data_tab
                            .sort_keys
                            .iter()
                            .map(|(c, dir)| {
                                let name = data_tab
                                    .page
                                    .columns
                                    .get(*c)
                                    .map(String::as_str)
                                    .unwrap_or("?");
                                let arrow = match dir {
                                    SortDir::Asc => "↑",
                                    SortDir::Desc => "↓",
                                };
                                format!("{name}{arrow}")
                            })
                            .collect::<Vec<_>>()
                            .join(", ");
                        let mut badge = format!(" | sort: {stack}");
                        if badge.chars().count() > 48 {
                            badge = badge.chars().take(47).collect::<String>() + "…";
                        }
                        badge
                    };
                    let search_badge = if data_tab.search_query.is_empty() {
                        String::new()
                    } else {
                        format!(
                            " | search '{}' ({} hits, Ctrl+G next)",
                            data_tab.search_query,
                            search_matches(data_tab).len()
                        )
                    };
                    let footer_text = format!(
                        " Page {} (showing {} rows{}){}{}{} | [v] row  [y] copy  [s/S] sort/clear  [</>] width  [Ctrl+F] filter  [Ctrl+G] search  [n]/[p] page  [w] Close",
                        data_tab.page.page + 1,
                        data_tab.page.records.len(),
                        total_str,
                        ro,
                        filter_badge.unwrap_or_default(),
                        search_badge
                    ) + &sort_badge;
                    Paragraph::new(Span::styled(footer_text, theme.dim()))
                };
                f.render_widget(p, chunks[2]);
            }
            WorkspaceTab::Console(console) => {
                query::render_query_console(f, chunks[1], console, is_focused, theme);

                // Contextual footer: once Tab moves the focus into the result
                // pane, that pane earns its own hints — without this, "v
                // expands a row" is undiscoverable and pressing v in the
                // editor just types the letter into the query.
                let footer_text = if console.focused_subpane == query::ConsoleSubpane::Result {
                    " [Ctrl+Enter/F5] Run Query | [v] row detail  [y] copy  [Ctrl+F] find  [Tab] editor  [w] Close Console Tab"
                } else {
                    " [Ctrl+Enter/F5] Run Query | [Tab] Switch Subpane | [Alt+W] Close Console Tab"
                };
                let p = Paragraph::new(Span::styled(footer_text, theme.dim()));
                f.render_widget(p, chunks[2]);
            }
            WorkspaceTab::Erd(erd_tab) => {
                erd::render_erd(f, chunks[1], erd_tab, is_focused, theme);

                let footer_text = " [h/j/k/l or Arrows] Pan Diagram | [w] Close ERD Tab";
                let p = Paragraph::new(Span::styled(footer_text, theme.dim()));
                f.render_widget(p, chunks[2]);
            }
        }
    }
}

fn render_grid(f: &mut Frame, area: Rect, tab: &mut DataTab, is_focused: bool, theme: &Theme) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(if is_focused { theme.accent() } else { theme.border() })
        .style(theme.base());
    tab.grid_hit_area = Some(block.inner(area));

    if tab.page.records.is_empty() {
        let inner = block.inner(area);
        f.render_widget(block, area);
        crate::ui::widgets::empty::render(
            f,
            inner,
            "Table has 0 records or page is empty",
            Some("Press [n]/[p] for pages or [w] to close tab"),
            theme,
        );
        return;
    }

    let num_cols = tab.page.columns.len();

    // Horizontal scroll: each column renders at its own width (default 16,
    // overridable per column) and only the ones that fit the pane are drawn —
    // the rest are reached via h/l (or the grid_col_rects the mouse handler
    // uses). If everything fits, the columns still grow to fill the pane.
    let inner_w = tab.grid_hit_area.map(|r| r.width).unwrap_or(80);
    let widths: Vec<u16> = (0..num_cols).map(|i| col_width(tab, i)).collect();

    // Keep the cursor column inside the rendered window however wide the
    // columns got: the 16-cell estimate `step_column` scrolls by is only an
    // estimate once widths vary, so reconcile with the real widths here.
    let mut col_offset = tab.scroll_offset_x.min(num_cols.saturating_sub(1));
    if tab.selected_col < col_offset {
        col_offset = tab.selected_col;
    } else {
        while tab.selected_col >= col_offset + fitting_columns(&widths, col_offset, inner_w)
            && col_offset + 1 < num_cols
        {
            col_offset += 1;
        }
    }
    tab.scroll_offset_x = col_offset;

    let take_n = fitting_columns(&widths, col_offset, inner_w).min(num_cols - col_offset);
    let show_all = col_offset + take_n >= num_cols;

    let constraints: Vec<Constraint> = widths[col_offset..col_offset + take_n]
        .iter()
        .map(|&w| {
            if show_all {
                Constraint::Min(w)
            } else {
                Constraint::Length(w)
            }
        })
        .collect();

    // Record each visible column's rendered rect so mouse clicks and
    // separator drags map to the exact widths the Table widget computes —
    // same Layout call (default flex, 1-cell column spacing) it makes.
    if let Some(inner) = tab.grid_hit_area {
        let rects = Layout::horizontal(constraints.clone()).spacing(1).split(inner);
        tab.grid_col_rects = rects.iter().map(|r| (r.x, r.width)).collect();
    }

    // Column highlight: when focused, every cell in the active column gets a
    // dim "ruler" background so the user can track the cursor across rows.
    // The active cell (row ∩ col) gets the full accent highlight.
    let col_highlight_bg = theme.panel;
    let active_cell_style = if is_focused {
        Style::default()
            .bg(theme.accent)
            .fg(theme.background)
            .add_modifier(Modifier::BOLD)
    } else {
        theme.selected_inactive().add_modifier(Modifier::BOLD)
    };
    let col_highlight_style = Style::default()
        .bg(col_highlight_bg)
        .fg(theme.accent);
    let row_highlight_style = if is_focused {
        theme.selected()
    } else {
        theme.selected_inactive()
    };

    // Sort indicator: direction plus the key's position, so a multi-column
    // sort shows which column decides and which only breaks ties.
    let sort_indicator = |abs_col: usize| -> String {
        match tab.sort_keys.iter().position(|(c, _)| *c == abs_col) {
            Some(i) => {
                let arrow = match tab.sort_keys[i].1 {
                    SortDir::Asc => "↑",
                    SortDir::Desc => "↓",
                };
                // Rank is only worth showing once more than one key is active.
                if tab.sort_keys.len() > 1 {
                    format!(" {arrow}{}", i + 1)
                } else {
                    format!(" {arrow}")
                }
            }
            None => String::new(),
        }
    };

    let header_cells = tab
        .page
        .columns
        .iter()
        .skip(col_offset)
        .take(take_n)
        .enumerate()
        .map(|(rel_idx, col)| {
            let abs_col = col_offset + rel_idx;
            let is_active_col = is_focused && abs_col == tab.selected_col;
            let style = if is_active_col {
                Style::default()
                    .bg(theme.accent)
                    .fg(theme.background)
                    .add_modifier(Modifier::BOLD)
            } else {
                theme.accent().add_modifier(Modifier::BOLD)
            };
            Cell::from(Span::styled(format!("{col}{}", sort_indicator(abs_col)), style))
        });
    let header = TableRow::new(header_cells).height(1).bottom_margin(1);

    let rec_refs = visible_records(tab);

    let rows: Vec<TableRow> = rec_refs
        .iter()
        .enumerate()
        .map(|(r_idx, record)| {
            // Keep the cursor visible when the grid is not the focused pane
            // (e.g. after Tab to the tree): only its intensity changes.
            let is_row_sel = r_idx == tab.selected_row;
            let cells = record.values.iter().skip(col_offset).take(take_n).enumerate().map(|(rel_idx, val)| {
                let abs_col = col_offset + rel_idx;
                let cell_str = val.display_str();
                let is_cell_sel = is_row_sel && abs_col == tab.selected_col;
                let is_col_sel = abs_col == tab.selected_col;
                // A search hit outranks the column highlight (but not the
                // cursor) so matches stay findable while navigating.
                let is_hit = cell_matches_search(val, &tab.search_query);
                let cell_style = if is_cell_sel {
                    active_cell_style
                } else if is_hit {
                    theme.warning().add_modifier(Modifier::BOLD)
                } else if is_row_sel {
                    row_highlight_style
                } else if is_col_sel {
                    col_highlight_style
                } else {
                    theme.base()
                };
                Cell::from(Span::styled(cell_str, cell_style))
            });
            TableRow::new(cells).height(1)
        })
        .collect();

    let table = Table::new(rows, constraints)
        .header(header)
        .block(block)
        .style(theme.base());

    let mut state = TableState::default();
    state.select(Some(tab.selected_row));

    f.render_stateful_widget(table, area, &mut state);
}

/// Compare two records on the given column, applying the sort direction.
/// Compare two rows across every sort key, in priority order: the first key
/// that separates them decides, the rest only break ties.
pub fn compare_by_keys(a: &Record, b: &Record, keys: &[(usize, SortDir)]) -> std::cmp::Ordering {
    for &(col, dir) in keys {
        let ord = compare_records(a, b, col, dir);
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
    }
    std::cmp::Ordering::Equal
}

pub fn compare_records(a: &Record, b: &Record, col: usize, dir: SortDir) -> std::cmp::Ordering {
    let va = a.values.get(col).unwrap_or(&crate::driver::Value::Null);
    let vb = b.values.get(col).unwrap_or(&crate::driver::Value::Null);
    let ord = compare_values(va, vb);
    match dir {
        SortDir::Asc => ord,
        SortDir::Desc => ord.reverse(),
    }
}

/// Order two cell values for client-side sorting. NULLs sort first
/// (ascending); numeric-like values compare numerically; everything else
/// falls back to the display string.
fn compare_values(a: &crate::driver::Value, b: &crate::driver::Value) -> std::cmp::Ordering {
    use crate::driver::Value;
    match (a, b) {
        (Value::Null, Value::Null) => std::cmp::Ordering::Equal,
        (Value::Null, _) => std::cmp::Ordering::Less,
        (_, Value::Null) => std::cmp::Ordering::Greater,
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        _ => {
            if let (Some(x), Some(y)) = (value_as_number(a), value_as_number(b)) {
                x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal)
            } else {
                a.display_str().cmp(&b.display_str())
            }
        }
    }
}

/// Interpret a cell value as a number for sorting, if it's numeric-like.
fn value_as_number(v: &crate::driver::Value) -> Option<f64> {
    use crate::driver::Value;
    match v {
        Value::Int(i) => Some(*i as f64),
        Value::UInt(u) => Some(*u as f64),
        Value::Float(f) => Some(*f),
        Value::Decimal(s) => s.parse::<f64>().ok(),
        _ => None,
    }
}

/// Renders the DDL popup and returns its `Rect` so callers can hit-test a
/// mouse click (click outside → dismiss).
/// Last scrollable line of the DDL popup body on a normal terminal —
/// the fixed 24-row frame minus its two border lines. The key handler
/// clamps against this so scrolling stops at the final line; the render
/// clamps again against the real inner height for small terminals.
pub fn ddl_popup_max_scroll(ddl: &str) -> u16 {
    const INNER_LINES: u16 = 22;
    (ddl.lines().count() as u16).saturating_sub(INNER_LINES)
}

fn render_ddl_popup(
    f: &mut Frame,
    area: Rect,
    cref: &CollectionRef,
    ddl: &str,
    scroll: u16,
    theme: &Theme,
) -> Rect {
    let width = 75.min(area.width.saturating_sub(4));
    let height = 24.min(area.height.saturating_sub(2));

    let popup_area = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };

    f.render_widget(Clear, popup_area);

    let title = format!(" DDL Schema: {} [y copy · j/k scroll · Esc close] ", cref);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.accent())
        .style(theme.panel())
        .title(title);

    let inner = block.inner(popup_area);
    f.render_widget(block, popup_area);

    // Long DDL (wide tables, many indexes) overflows the fixed popup.
    // Clamp the offset so scrolling past the end can never blank it.
    let max_scroll = (ddl.lines().count() as u16).saturating_sub(inner.height);
    let p = Paragraph::new(ddl)
        .style(theme.base())
        .scroll((scroll.min(max_scroll), 0));
    f.render_widget(p, inner);

    popup_area
}

fn render_export_modal(
    f: &mut Frame,
    area: Rect,
    modal: &ExportModalState,
    theme: &Theme,
) {
    let width = 76.min(area.width.saturating_sub(4));
    let height = 10.min(area.height.saturating_sub(2));

    let popup_area = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };

    f.render_widget(Clear, popup_area);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.accent())
        .style(theme.panel())
        .title(" Export Dataset [Ctrl+E] ");

    let inner = block.inner(popup_area);
    f.render_widget(block, popup_area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // Format selector
            Constraint::Length(1), // What gets exported
            Constraint::Length(3), // Path input box
            Constraint::Length(1), // Help hints
        ])
        .split(inner);

    // 1. Format selector
    let mut format_spans = vec![Span::styled(" Format: ", theme.dim())];
    for fmt in &ExportFormat::ALL {
        let is_selected = modal.format == *fmt;
        let is_field_active = modal.active_field == 0;
        let style = if is_selected && is_field_active {
            theme.accent().add_modifier(Modifier::BOLD | Modifier::REVERSED)
        } else if is_selected {
            theme.accent().add_modifier(Modifier::BOLD)
        } else {
            theme.dim()
        };
        let radio = if is_selected { "[● " } else { "[○ " };
        format_spans.push(Span::styled(format!("{radio}{}] ", fmt.name().split(" (").next().unwrap_or_default()), style));
    }
    f.render_widget(Paragraph::new(Line::from(format_spans)), chunks[0]);

    let rows = match &modal.source {
        None => "the query result".to_string(),
        Some(crate::export::ExportSource { filter: None, .. }) => "the whole table".to_string(),
        Some(crate::export::ExportSource { filter: Some(f), .. }) if f.op.needs_value() => {
            format!("all where {} {} {}", f.column, f.op.label(), f.value)
        }
        Some(crate::export::ExportSource { filter: Some(f), .. }) => {
            format!("all where {} {}", f.column, f.op.label())
        }
    };
    f.render_widget(
        Paragraph::new(Span::styled(format!(" Rows:   {rows}"), theme.dim())),
        chunks[1],
    );

    // 2. Path input box
    let path_border = if modal.active_field == 1 { theme.accent() } else { theme.border() };
    let path_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(path_border)
        .title(" Destination File Path ");
    let path_inner = path_block.inner(chunks[2]);
    f.render_widget(path_block, chunks[2]);
    let path_line = if modal.active_field == 1 {
        Line::from(modal.target_path.line_spans(path_inner.width as usize, theme.base()))
    } else {
        Line::from(Span::styled(modal.target_path.text(), theme.base()))
    };
    f.render_widget(Paragraph::new(path_line), path_inner);

    // 3. Hints
    let hint = "[Tab] Field  [←/→] Format  [Enter] Export  [Esc] Cancel";
    f.render_widget(Paragraph::new(Span::styled(hint, theme.dim())).alignment(Alignment::Center), chunks[3]);
}

/// Server-side filter modal (`/` or Ctrl+F): pick a column, an operator the
/// active driver supports, and (when the operator takes one) a value, then
/// Enter applies it as the tab's `row_filter` and re-fetches page 1.
fn render_filter_modal(f: &mut Frame, area: Rect, modal: &FilterModalState, theme: &Theme) {
    let show_value = modal
        .operators
        .get(modal.op_idx)
        .map(|op| op.needs_value())
        .unwrap_or(true);

    let width = 76.min(area.width.saturating_sub(4));
    // Up to 6 visible rows in the column list; the value row disappears
    // entirely for an operand-less operator (IS NULL and friends).
    let list_rows: u16 = (modal.columns.len().clamp(1, 6)) as u16;
    let value_rows: u16 = if show_value { 3 } else { 0 };
    let height = (list_rows + 6 + value_rows).min(area.height.saturating_sub(2));

    let popup_area = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };

    f.render_widget(Clear, popup_area);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.accent())
        .style(theme.panel())
        .title(" Filter Rows [Ctrl+F] ");

    let inner = block.inner(popup_area);
    f.render_widget(block, popup_area);

    let mut constraints = vec![
        Constraint::Length(list_rows + 2), // Column list (bordered)
        Constraint::Length(1),             // Operator row
    ];
    if show_value {
        constraints.push(Constraint::Length(3)); // Value input (bordered)
    }
    constraints.push(Constraint::Length(1)); // Hint line

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(inner);

    // 1. Column list — a scrolling window kept centered on `column_idx`.
    let col_border = if modal.field == FilterModalField::Column { theme.accent() } else { theme.border() };
    let col_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(col_border)
        .title(" Column ");
    let col_inner = col_block.inner(chunks[0]);
    f.render_widget(col_block, chunks[0]);

    let visible = col_inner.height as usize;
    let scroll = if visible == 0 || modal.column_idx < visible {
        0
    } else {
        modal.column_idx + 1 - visible
    };
    let col_lines: Vec<Line> = modal
        .columns
        .iter()
        .enumerate()
        .skip(scroll)
        .take(visible)
        .map(|(i, name)| {
            let selected = i == modal.column_idx;
            let style = if selected && modal.field == FilterModalField::Column {
                theme.accent().add_modifier(Modifier::BOLD | Modifier::REVERSED)
            } else if selected {
                theme.accent().add_modifier(Modifier::BOLD)
            } else {
                theme.base()
            };
            let marker = if selected { "▶ " } else { "  " };
            Line::from(Span::styled(format!("{marker}{name}"), style))
        })
        .collect();
    f.render_widget(Paragraph::new(col_lines), col_inner);

    // 2. Operator picker — a single "◀ label ▶" row, per operator the
    // active driver actually supports.
    let op_style = if modal.field == FilterModalField::Operator {
        theme.accent().add_modifier(Modifier::BOLD | Modifier::REVERSED)
    } else {
        theme.accent().add_modifier(Modifier::BOLD)
    };
    let op_label = modal.operators.get(modal.op_idx).map(|op| op.label()).unwrap_or("?");
    let op_line = Line::from(vec![
        Span::styled(" Operator: ", theme.dim()),
        Span::styled(format!("◀ {op_label} ▶"), op_style),
    ]);
    f.render_widget(Paragraph::new(op_line), chunks[1]);

    // 3. Value input — hidden entirely for an operator that takes no operand.
    if show_value {
        let val_border = if modal.field == FilterModalField::Value { theme.accent() } else { theme.border() };
        let val_block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(val_border)
            .title(" Value ");
        let val_inner = val_block.inner(chunks[2]);
        f.render_widget(val_block, chunks[2]);
        let value_line = if modal.field == FilterModalField::Value {
            Line::from(modal.value.line_spans(val_inner.width as usize, theme.base()))
        } else {
            Line::from(Span::styled(modal.value.text(), theme.base()))
        };
        f.render_widget(Paragraph::new(value_line), val_inner);
    }

    // 4. Hint line
    let hint = "[Tab] Field  [↑/↓] Change  [Enter] Apply  [Ctrl+X] Clear  [Esc] Cancel";
    let hint_idx = chunks.len() - 1;
    f.render_widget(
        Paragraph::new(Span::styled(hint, theme.dim())).alignment(Alignment::Center),
        chunks[hint_idx],
    );
}

fn render_cell_edit_modal(
    f: &mut Frame,
    area: Rect,
    modal: &mut CellEditModalState,
    theme: &Theme,
) {
    let width = 90.min(area.width.saturating_sub(4));
    // Popup border + input border on both sides, plus one cell so the caret
    // still has somewhere to sit after a full row.
    let wrap_width = (width as usize).saturating_sub(5).max(1);
    modal.input.set_wrap_width(wrap_width);

    // Two borders each for popup and input box, two hint lines. The box grows
    // with the value, but starts at three rows so it doesn't jump around.
    const CHROME: u16 = 6;
    let max_rows = area.height.saturating_sub(CHROME + 2).clamp(1, 14);
    let wanted = if modal.is_boolean { 1 } else { modal.input.rows(wrap_width).len().max(3) };
    let visible_rows = wanted.min(max_rows as usize) as u16;
    let height = (visible_rows + CHROME).min(area.height.saturating_sub(2));

    let popup_area = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };

    f.render_widget(Clear, popup_area);

    let nullable_tag = if modal.is_nullable { "nullable" } else { "NOT NULL" };
    let title = format!(
        " Edit {}.{} · {} · {nullable_tag} · row {} ",
        modal.collection.name,
        modal.column_name,
        modal.data_type,
        modal.row_idx + 1,
    );
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.accent())
        .style(theme.panel())
        .title(title);

    let inner = block.inner(popup_area);
    f.render_widget(block, popup_area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(visible_rows + 2), // Input box / boolean options
            Constraint::Length(1),                // Main actions
            Constraint::Length(1),                // Editing shortcuts
        ])
        .split(inner);

    if modal.is_boolean {
        // Boolean dropdown: true / false / NULL (only when nullable).
        let options: [(&str, usize); 3] = [("true", 0), ("false", 1), ("NULL", 2)];
        let mut lines = Vec::new();
        for (label, idx) in options.iter() {
            if *idx > 1 && !modal.is_nullable {
                continue;
            }
            let is_sel = modal.bool_selection == *idx;
            let style = if is_sel {
                theme.selected()
            } else {
                theme.base()
            };
            lines.push(Line::from(Span::styled(
                format!("  {} {label}", if is_sel { "▶" } else { " " }),
                style,
            )));
        }
        f.render_widget(Paragraph::new(lines), chunks[0]);

        let hint_line = Line::from(vec![
            Span::styled("[↑/↓] ", theme.accent().add_modifier(Modifier::BOLD)),
            Span::styled("choose  ", theme.dim()),
            Span::styled("[Enter] ", theme.accent()),
            Span::styled("Review SQL  ", theme.dim()),
            Span::styled("[Esc] ", theme.accent()),
            Span::styled("Cancel", theme.dim()),
        ]);
        f.render_widget(Paragraph::new(hint_line).alignment(Alignment::Center), chunks[1]);
        return;
    }

    let input_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.accent());
    let input_inner = input_block.inner(chunks[0]);
    f.render_widget(input_block, chunks[0]);

    if modal.is_null {
        f.render_widget(Paragraph::new(null_span(theme)), input_inner);
    } else {
        render_text_input(f, input_inner, &modal.input, wrap_width, theme);
    }

    f.render_widget(
        key_hints(
            &[("Enter", "Review SQL"), ("Alt+Enter", "New line"), ("Esc", "Cancel")],
            theme,
        ),
        chunks[1],
    );
    let mut edit_hints = vec![("Ctrl+U", "Clear line"), ("Ctrl+G", "Revert")];
    if modal.is_nullable {
        edit_hints.push(("Ctrl+N", "Set NULL"));
    }
    f.render_widget(key_hints(&edit_hints, theme), chunks[2]);
}

/// SQL NULL, styled so it can't be mistaken for the text "NULL".
fn null_span(theme: &Theme) -> Span<'static> {
    Span::styled(
        "NULL",
        Style::default()
            .fg(theme.warning)
            .add_modifier(Modifier::BOLD | Modifier::ITALIC),
    )
}

/// Paint `input` wrapped at `wrap_width`, scrolled so the caret is visible.
/// `area` should be one cell wider, for the caret after a full row.
fn render_text_input(
    f: &mut Frame,
    area: Rect,
    input: &TextInput,
    wrap_width: usize,
    theme: &Theme,
) {
    let (caret_row, caret_col) = input.caret(wrap_width);
    let visible = area.height as usize;
    // Keep the caret on the last visible row once the value overflows.
    let top = (caret_row + 1).saturating_sub(visible);
    let lines: Vec<Line> = input
        .rows(wrap_width)
        .into_iter()
        .skip(top)
        .take(visible)
        .map(Line::from)
        .collect();
    f.render_widget(Paragraph::new(lines).style(theme.base()), area);

    let caret = Rect {
        x: area.x + caret_col as u16,
        y: area.y + (caret_row - top) as u16,
        width: 1,
        height: 1,
    }
    .intersection(area);
    f.buffer_mut()
        .set_style(caret, Style::default().add_modifier(Modifier::REVERSED));
}

/// One centred line of `[key] label` hints.
fn key_hints(hints: &[(&str, &str)], theme: &Theme) -> Paragraph<'static> {
    let mut spans = Vec::new();
    for (key, label) in hints {
        spans.push(Span::styled(format!("[{key}] "), theme.accent()));
        spans.push(Span::styled(format!("{label}  "), theme.dim()));
    }
    Paragraph::new(Line::from(spans)).alignment(Alignment::Center)
}

/// `text` on one line, cut with an ellipsis to fit `width` cells.
fn fit_cells(text: &str, width: usize) -> String {
    let mut rows = TextInput::new(&text.replace('\n', "⏎")).rows(width);
    if rows.len() == 1 {
        return rows.remove(0);
    }
    let mut cut = TextInput::new(&text.replace('\n', "⏎"))
        .rows(width.saturating_sub(1))
        .remove(0);
    cut.push('…');
    cut
}

fn render_sql_confirm_modal(
    f: &mut Frame,
    area: Rect,
    modal: &SqlConfirmModalState,
    theme: &Theme,
) {
    let width = 90.min(area.width.saturating_sub(4));
    // Wrapped, so the WHERE clause is visible before anything is executed.
    const CHROME: u16 = 6;
    let max_rows = area.height.saturating_sub(CHROME + 2).max(1) as usize;
    let mut sql_rows =
        TextInput::new(&modal.sql_query).rows((width as usize).saturating_sub(4));
    if sql_rows.len() > max_rows && max_rows >= 3 {
        // A long value is cut in the middle: the WHERE clause is at the end.
        let head = (max_rows - 1) / 2;
        let tail = max_rows - 1 - head;
        let hidden = sql_rows.len() - head - tail;
        sql_rows.splice(head..head + hidden, [format!("… {hidden} more lines …")]);
    }
    let height = (sql_rows.len() as u16 + CHROME).min(area.height.saturating_sub(2));

    let popup_area = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };

    f.render_widget(Clear, popup_area);

    let title = format!(
        " Confirm Safe SQL Mutation (Row #{}) ",
        modal.row_idx + 1
    );
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.error())
        .style(theme.panel())
        .title(title);

    let inner = block.inner(popup_area);
    f.render_widget(block, popup_area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // Warning
            Constraint::Min(3),    // SQL snippet box
            Constraint::Length(1), // Action hints
        ])
        .split(inner);

    let warning = Line::from(vec![
        Span::styled("⚠️  Ready to execute this statement:", theme.warning().add_modifier(Modifier::BOLD)),
    ]);
    f.render_widget(Paragraph::new(warning), chunks[0]);

    let sql_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.border());
    let sql_inner = sql_block.inner(chunks[1]);
    f.render_widget(sql_block, chunks[1]);
    f.render_widget(Paragraph::new(sql_rows.join("\n")).style(theme.base()), sql_inner);

    let hints = Line::from(vec![
        Span::styled("[Enter] Execute", theme.accent().add_modifier(Modifier::BOLD)),
        Span::styled("  |  ", theme.dim()),
        Span::styled(
            if modal.return_to.is_some() { "[Esc] Back to editing" } else { "[Esc] Cancel" },
            theme.dim(),
        ),
    ]);
    f.render_widget(Paragraph::new(hints).alignment(Alignment::Center), chunks[2]);
}

/// Renders the INSERT-row form: the column list on top, and below it the same
/// text editor the cell editor uses, for the focused column.
fn render_insert_row_modal(
    f: &mut Frame,
    area: Rect,
    modal: &mut InsertRowModalState,
    theme: &Theme,
) {
    let width = 90.min(area.width.saturating_sub(4));
    let wrap_width = (width as usize).saturating_sub(5).max(1);
    let n_cols = modal.column_meta.len();

    // Popup borders (2), editor box (3 rows + 2 borders), two hint lines.
    const EDITOR_H: u16 = 5;
    const CHROME: u16 = 2 + EDITOR_H + 2;
    let list_h = (n_cols as u16)
        .min(area.height.saturating_sub(CHROME + 2))
        .max(1);
    let height = (list_h + CHROME).min(area.height.saturating_sub(2));

    let popup_area = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };
    f.render_widget(Clear, popup_area);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.accent())
        .style(theme.panel())
        .title(format!(
            " Insert into {}.{} · column {}/{n_cols} ",
            modal.collection.namespace.0,
            modal.collection.name,
            modal.focused_field + 1,
        ));
    let inner = block.inner(popup_area);
    f.render_widget(block, popup_area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(list_h),
            Constraint::Length(EDITOR_H),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(inner);

    // Column list, scrolled so the focused column is always on screen.
    const NAME_W: usize = 22;
    const TYPE_W: usize = 16;
    let value_w = (inner.width as usize).saturating_sub(NAME_W + TYPE_W + 4).max(1);
    let top = (modal.focused_field + 1).saturating_sub(list_h as usize);
    let lines: Vec<Line> = modal
        .column_meta
        .iter()
        .zip(&modal.fields)
        .enumerate()
        .skip(top)
        .take(list_h as usize)
        .map(|(i, (col, field))| {
            let focused = i == modal.focused_field;
            let name_style = if focused {
                theme.accent().add_modifier(Modifier::BOLD)
            } else {
                theme.base()
            };
            let value = match field {
                InsertField::Skip => Span::styled("default", theme.dim()),
                InsertField::Null => null_span(theme),
                InsertField::Bool(b) => Span::styled(b.to_string(), theme.base()),
                InsertField::Text(t) => Span::styled(fit_cells(&t.text(), value_w), theme.base()),
            };
            let name = fit_cells(&col.name, NAME_W);
            let data_type = fit_cells(&col.data_type, TYPE_W);
            let pad = |s: &str, w: usize| {
                " ".repeat(w.saturating_sub(unicode_width::UnicodeWidthStr::width(s)))
            };
            Line::from(vec![
                Span::styled(if focused { "▶ " } else { "  " }, theme.accent()),
                Span::styled(format!("{name}{} ", pad(&name, NAME_W)), name_style),
                Span::styled(format!("{data_type}{} ", pad(&data_type, TYPE_W)), theme.dim()),
                value,
            ])
        })
        .collect();
    f.render_widget(Paragraph::new(lines), chunks[0]);

    // Editor for the focused column.
    let nullable = modal.column_meta[modal.focused_field].is_nullable;
    let is_boolean = modal.focused_is_boolean();
    let col = &modal.column_meta[modal.focused_field];
    let editor_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.accent())
        .title(format!(
            " {} · {} · {} ",
            col.name,
            col.data_type,
            if nullable { "nullable" } else { "NOT NULL" },
        ));
    let editor_inner = editor_block.inner(chunks[1]);
    f.render_widget(editor_block, chunks[1]);

    let field = &mut modal.fields[modal.focused_field];
    if is_boolean {
        let mut options = vec![
            ("default", matches!(field, InsertField::Skip)),
            ("true", matches!(field, InsertField::Bool(true))),
            ("false", matches!(field, InsertField::Bool(false))),
        ];
        if nullable {
            options.push(("NULL", matches!(field, InsertField::Null)));
        }
        let mut spans = Vec::new();
        for (label, selected) in options {
            let style = if selected { theme.selected() } else { theme.dim() };
            spans.push(Span::styled(format!(" {label} "), style));
            spans.push(Span::raw(" "));
        }
        f.render_widget(Paragraph::new(Line::from(spans)), editor_inner);
    } else {
        match field {
            InsertField::Null => f.render_widget(Paragraph::new(null_span(theme)), editor_inner),
            InsertField::Text(input) => {
                input.set_wrap_width(wrap_width);
                render_text_input(f, editor_inner, input, wrap_width, theme);
            }
            _ => {
                f.render_widget(
                    Paragraph::new(Span::styled(
                        "  left out, the database fills in its default",
                        theme.dim(),
                    )),
                    editor_inner,
                );
                render_text_input(
                    f,
                    Rect { width: editor_inner.width.min(1), ..editor_inner },
                    &TextInput::new(""),
                    1,
                    theme,
                );
            }
        }
    }

    f.render_widget(
        key_hints(
            &[("Tab/↓", "Next"), ("Shift+Tab/↑", "Previous"), ("Enter", "Insert"), ("Esc", "Cancel")],
            theme,
        ),
        chunks[2],
    );
    let mut edit_hints = if is_boolean {
        vec![("←/→", "Choose")]
    } else {
        vec![("Alt+Enter", "New line")]
    };
    edit_hints.push(("Ctrl+G", "Use default"));
    if nullable {
        edit_hints.push(("Ctrl+N", "Set NULL"));
    }
    f.render_widget(key_hints(&edit_hints, theme), chunks[3]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::Value;

    #[test]
    fn test_follow_detail_scroll_keeps_selection_in_view() {
        // Inside the window: scroll stays put.
        assert_eq!(follow_detail_scroll(3, 0), 0);
        assert_eq!(follow_detail_scroll(16, 0), 0);
        // Stepping past the bottom edge pushes the window forward.
        assert_eq!(follow_detail_scroll(17, 0), 1);
        assert_eq!(follow_detail_scroll(30, 1), 14);
        // Stepping back above the window pulls it to the selection.
        assert_eq!(follow_detail_scroll(0, 14), 0);
        assert_eq!(follow_detail_scroll(10, 14), 10);
        // Never scrolls past the very last column.
        assert_eq!(follow_detail_scroll(2, 2), 2);
    }

    fn record(values: Vec<Value>) -> Record {
        Record { values }
    }

    /// Minimal `DataTab` over `columns`/`records` for the display-order and
    /// search helpers.
    fn tab_with(columns: &[&str], records: Vec<Record>) -> DataTab {
        DataTab {
            collection: CollectionRef {
                namespace: Namespace("main".to_string()),
                name: "t".to_string(),
            },
            page: RecordPage {
                columns: columns.iter().map(|c| c.to_string()).collect(),
                records,
                page: 0,
                page_size: 50,
                total_records: None,
            },
            selected_row: 0,
            selected_col: 0,
            scroll_offset_x: 0,
            column_meta: Vec::new(),
            foreign_keys: Vec::new(),
            sort_keys: Vec::new(),
            row_filter: None,
            filter_modal: None,
            read_only: false,
            grid_hit_area: None,
            grid_col_rects: Vec::new(),
            col_widths: std::collections::HashMap::new(),
            row_detail: false,
            row_detail_scroll: 0,
            search_query: String::new(),
            search_editing: false,
            search_buffer: TextInput::default(),
        }
    }

    #[test]
    fn test_cell_matches_search_is_case_insensitive_on_displayed_text() {
        assert!(cell_matches_search(&Value::String("Ada".into()), "ada"));
        assert!(cell_matches_search(&Value::String("ada".into()), "AD"));
        assert!(cell_matches_search(&Value::Int(1234), "23"));
        // NULL is searchable by what the grid actually shows.
        assert!(cell_matches_search(&Value::Null, "null"));
        assert!(!cell_matches_search(&Value::String("bob".into()), "ada"));
        // An empty query must never match, or every cell would light up.
        assert!(!cell_matches_search(&Value::String("bob".into()), ""));
    }

    #[test]
    fn test_search_matches_uses_display_order_not_storage_order() {
        let mut tab = tab_with(
            &["id", "name"],
            vec![
                record(vec![Value::Int(1), Value::String("zoe".into())]),
                record(vec![Value::Int(2), Value::String("ada".into())]),
            ],
        );
        tab.search_query = "ada".to_string();
        // Natural order: "ada" is the second row.
        assert_eq!(search_matches(&tab), vec![(1, 1)]);

        // Sorted by name, "ada" moves to the top — the match must follow the
        // rows the user can actually see.
        tab.sort_keys = vec![(1, SortDir::Asc)];
        assert_eq!(search_matches(&tab), vec![(0, 1)]);

        // No query -> no matches at all.
        tab.search_query.clear();
        assert!(search_matches(&tab).is_empty());
    }

    #[test]
    fn test_set_page_keeps_headers_and_selection_valid_without_rows() {
        let mut tab = tab_with(&["id"], vec![record(vec![Value::Int(1)]), record(vec![Value::Int(2)])]);
        tab.selected_row = 1;
        let empty = RecordPage { columns: Vec::new(), records: Vec::new(), ..tab.page.clone() };
        tab.set_page(empty);
        assert_eq!(tab.page.columns, ["id"]);
        assert_eq!(tab.selected_row, 0);
    }

    #[test]
    fn test_object_search_ignores_case_and_matches_qualified_names() {
        let obj = |name: &str| {
            let r = CollectionRef { namespace: Namespace("Shop".to_string()), name: name.to_string() };
            (r, SearchKind::Table)
        };
        let mut s = ObjectSearchState {
            query: TextInput::new("shop.JOB"),
            results: vec![obj("jobs"), obj("users")],
            selected: 0,
        };
        assert_eq!(s.matches().len(), 1);
        s.query = TextInput::new("");
        assert_eq!(s.matches().len(), 2);
    }

    fn cell_editor(original: Value) -> CellEditModalState {
        CellEditModalState {
            collection: CollectionRef {
                namespace: Namespace("main".to_string()),
                name: "t".to_string(),
            },
            column_name: "c".to_string(),
            data_type: "TEXT".to_string(),
            row_idx: 0,
            columns: vec!["c".to_string()],
            row: record(vec![original.clone()]),
            input: CellEditModalState::initial_input(&original),
            is_null: matches!(original, Value::Null),
            original,
            is_nullable: true,
            is_boolean: false,
            bool_selection: 2,
        }
    }

    fn press(edit: &mut CellEditModalState, code: KeyCode, mods: KeyModifiers) -> CellEditOutcome {
        edit.handle_key(KeyEvent::new(code, mods))
    }

    /// Opening a NULL cell used to load the text "NULL", so Enter wrote the
    /// string 'NULL' over it.
    #[test]
    fn test_cell_editor_treats_null_as_null() {
        let mut edit = cell_editor(Value::Null);
        assert!(edit.is_unchanged());
        press(&mut edit, KeyCode::Left, KeyModifiers::NONE);
        assert!(edit.is_unchanged());
        press(&mut edit, KeyCode::Char('a'), KeyModifiers::NONE);
        assert_eq!(edit.value(), "a");
        press(&mut edit, KeyCode::Char('g'), KeyModifiers::CONTROL);
        assert!(edit.is_unchanged());
        // Backspace on NULL is how an empty string is entered.
        press(&mut edit, KeyCode::Backspace, KeyModifiers::NONE);
        assert_eq!(edit.value(), "");
        assert!(!edit.is_unchanged());
        // The text "NULL" is a different value from SQL NULL.
        let edit = cell_editor(Value::String("NULL".into()));
        assert!(edit.is_unchanged() && !edit.is_null);
    }

    fn insert_form(columns: &[(&str, &str, bool)]) -> InsertRowModalState {
        let meta = columns
            .iter()
            .map(|(name, data_type, is_nullable)| ColumnMeta {
                name: name.to_string(),
                data_type: data_type.to_string(),
                is_nullable: *is_nullable,
                is_primary_key: false,
                is_unique: false,
                is_foreign_key: false,
                extra: None,
            })
            .collect();
        InsertRowModalState::new(
            CollectionRef { namespace: Namespace("main".to_string()), name: "t".to_string() },
            meta,
        )
    }

    fn literals(form: &InsertRowModalState) -> Vec<Option<String>> {
        form.fields.iter().map(|f| f.sql_literal("SQLite")).collect()
    }

    #[test]
    fn test_insert_form_edits_text_null_and_booleans() {
        let mut form = insert_form(&[("a", "TEXT", false), ("b", "TEXT", true), ("c", "BOOLEAN", false)]);
        let tap = |form: &mut InsertRowModalState, code, mods| form.handle_key(KeyEvent::new(code, mods));
        const NONE: KeyModifiers = KeyModifiers::NONE;
        const CTRL: KeyModifiers = KeyModifiers::CONTROL;

        for c in ['x', '\''] {
            tap(&mut form, KeyCode::Char(c), NONE);
        }
        tap(&mut form, KeyCode::Home, NONE);
        tap(&mut form, KeyCode::Char('n'), NONE);
        assert_eq!(tap(&mut form, KeyCode::Char('n'), CTRL), InsertRowOutcome::NotNullable);
        tap(&mut form, KeyCode::Tab, NONE);
        tap(&mut form, KeyCode::Char('n'), CTRL);
        // Caret keys don't turn NULL into text.
        tap(&mut form, KeyCode::Left, NONE);
        tap(&mut form, KeyCode::Down, NONE);
        tap(&mut form, KeyCode::Char('f'), NONE);
        assert_eq!(
            literals(&form),
            vec![Some("'nx'''".into()), Some("NULL".into()), Some("false".into())]
        );
        tap(&mut form, KeyCode::Char('g'), CTRL);
        tap(&mut form, KeyCode::Up, NONE);
        tap(&mut form, KeyCode::Backspace, NONE);
        assert_eq!(literals(&form), vec![Some("'nx'''".into()), None, None]);
    }

    #[test]
    fn test_insert_form_arrows_walk_multiline_text_before_leaving_the_field() {
        let mut form = insert_form(&[("a", "TEXT", true), ("b", "TEXT", true)]);
        form.paste("one\ntwo");
        let up = KeyEvent::new(KeyCode::Up, KeyModifiers::NONE);
        form.handle_key(up);
        assert_eq!(form.focused_field, 0);
        form.handle_key(up);
        assert_eq!(form.focused_field, 1);
    }

    #[test]
    fn test_insert_form_esc_asks_before_discarding_values() {
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        let mut form = insert_form(&[("a", "TEXT", true)]);
        assert_eq!(form.handle_key(esc), InsertRowOutcome::Close);
        form.paste("x");
        assert_eq!(form.handle_key(esc), InsertRowOutcome::ConfirmDiscard);
        // Going on typing takes the first Esc back.
        form.paste("y");
        assert_eq!(form.handle_key(esc), InsertRowOutcome::ConfirmDiscard);
        assert_eq!(form.handle_key(esc), InsertRowOutcome::Close);
    }

    #[test]
    fn test_cell_editor_set_null_and_back() {
        let mut edit = cell_editor(Value::String("ada".into()));
        press(&mut edit, KeyCode::Char('n'), KeyModifiers::CONTROL);
        assert_eq!(edit.value(), crate::app::NULL_SENTINEL);
        press(&mut edit, KeyCode::Backspace, KeyModifiers::NONE);
        assert_eq!(edit.value(), "ada");
        edit.is_nullable = false;
        assert_eq!(
            press(&mut edit, KeyCode::Char('n'), KeyModifiers::CONTROL),
            CellEditOutcome::NotNullable
        );
        assert_eq!(edit.value(), "ada");
        assert_eq!(press(&mut edit, KeyCode::Esc, KeyModifiers::NONE), CellEditOutcome::Close);
    }

    /// `selected_row` indexes the DISPLAYED rows. Row actions (copy, edit and
    /// especially DELETE) used to read `page.records` in natural order, so with
    /// a sort or filter active they targeted a different row than the one the
    /// user had highlighted.
    #[test]
    fn test_selected_row_resolves_through_the_displayed_order() {
        let mut tab = tab_with(
            &["id"],
            vec![
                record(vec![Value::Int(30)]),
                record(vec![Value::Int(10)]),
                record(vec![Value::Int(20)]),
            ],
        );
        // Sorted ascending the display order is 10, 20, 30.
        tab.sort_keys = vec![(0, SortDir::Asc)];
        tab.selected_row = 0;

        let displayed = visible_records(&tab);
        assert_eq!(displayed[tab.selected_row].values[0].display_str(), "10");
        // The natural-order read that used to back DELETE points elsewhere.
        assert_eq!(tab.page.records[tab.selected_row].values[0].display_str(), "30");
    }

    #[test]
    fn test_multi_column_sort_uses_later_keys_only_to_break_ties() {
        // (status, priority): sorting by status first must group the statuses,
        // with priority deciding only inside each group.
        let mut tab = tab_with(
            &["status", "priority"],
            vec![
                record(vec![Value::String("open".into()), Value::Int(2)]),
                record(vec![Value::String("done".into()), Value::Int(9)]),
                record(vec![Value::String("open".into()), Value::Int(1)]),
                record(vec![Value::String("done".into()), Value::Int(3)]),
            ],
        );
        tab.sort_keys = vec![(0, SortDir::Asc), (1, SortDir::Asc)];

        let got: Vec<String> = visible_records(&tab)
            .iter()
            .map(|r| format!("{}/{}", r.values[0].display_str(), r.values[1].display_str()))
            .collect();
        assert_eq!(got, vec!["done/3", "done/9", "open/1", "open/2"]);

        // Flipping only the secondary key reorders within each group, not across.
        tab.sort_keys = vec![(0, SortDir::Asc), (1, SortDir::Desc)];
        let got: Vec<String> = visible_records(&tab)
            .iter()
            .map(|r| format!("{}/{}", r.values[0].display_str(), r.values[1].display_str()))
            .collect();
        assert_eq!(got, vec!["done/9", "done/3", "open/2", "open/1"]);
    }

    #[test]
    fn test_sort_key_order_decides_priority() {
        let rows = vec![
            record(vec![Value::String("b".into()), Value::Int(1)]),
            record(vec![Value::String("a".into()), Value::Int(2)]),
        ];
        let mut tab = tab_with(&["name", "n"], rows);

        // Primary = name -> "a" first.
        tab.sort_keys = vec![(0, SortDir::Asc), (1, SortDir::Asc)];
        assert_eq!(visible_records(&tab)[0].values[0].display_str(), "a");

        // Swap the priority -> the numeric column decides instead.
        tab.sort_keys = vec![(1, SortDir::Asc), (0, SortDir::Asc)];
        assert_eq!(visible_records(&tab)[0].values[0].display_str(), "b");
    }

    #[test]
    fn test_compare_by_keys_is_equal_when_no_key_separates() {
        let a = record(vec![Value::Int(1), Value::String("x".into())]);
        let b = record(vec![Value::Int(1), Value::String("x".into())]);
        assert_eq!(
            compare_by_keys(&a, &b, &[(0, SortDir::Asc), (1, SortDir::Asc)]),
            std::cmp::Ordering::Equal
        );
        // No keys at all leaves everything equal, i.e. natural order.
        assert_eq!(compare_by_keys(&a, &b, &[]), std::cmp::Ordering::Equal);
    }

    #[test]
    fn test_multi_column_sort_nulls_tie_break_on_later_keys() {
        // NULL keeps the single-column semantics (first ascending) and only
        // ties against other NULLs, so the next key decides between them.
        let a = record(vec![Value::Null, Value::Int(2)]);
        let b = record(vec![Value::Null, Value::Int(1)]);
        let c = record(vec![Value::Int(0), Value::Int(9)]);
        assert_eq!(
            compare_by_keys(&a, &b, &[(0, SortDir::Asc), (1, SortDir::Asc)]),
            std::cmp::Ordering::Greater
        );
        // NULLs still lead the ascending sort ahead of real values.
        assert_eq!(
            compare_by_keys(&a, &c, &[(0, SortDir::Asc), (1, SortDir::Asc)]),
            std::cmp::Ordering::Less
        );
        // Descending on the primary flips the NULL group to the end, and the
        // NULL-vs-NULL tie still falls through to the secondary key.
        assert_eq!(
            compare_by_keys(&a, &c, &[(0, SortDir::Desc), (1, SortDir::Asc)]),
            std::cmp::Ordering::Greater
        );
        assert_eq!(
            compare_by_keys(&a, &b, &[(0, SortDir::Desc), (1, SortDir::Asc)]),
            std::cmp::Ordering::Greater
        );
    }

    #[test]
    fn test_sort_is_stable_for_rows_equal_on_every_key() {
        // Rows the keys can't separate must keep the order the server sent —
        // otherwise paging a sorted grid would shuffle duplicates around.
        let mut tab = tab_with(
            &["k", "v"],
            vec![
                record(vec![Value::Int(1), Value::String("first".into())]),
                record(vec![Value::Int(1), Value::String("second".into())]),
                record(vec![Value::Int(1), Value::String("third".into())]),
            ],
        );
        tab.sort_keys = vec![(0, SortDir::Asc)];
        let got: Vec<String> = visible_records(&tab)
            .iter()
            .map(|r| r.values[1].display_str())
            .collect();
        assert_eq!(got, vec!["first", "second", "third"]);
    }

    #[test]
    fn test_resize_col_width_steps_and_clamps() {
        let mut tab = tab_with(&["a"], vec![]);
        assert_eq!(col_width(&tab, 0), COL_WIDTH_DEFAULT);

        // Grows by the step and remembers the override.
        let w = resize_col_width(&mut tab, 0, i32::from(COL_WIDTH_STEP));
        assert_eq!(w, COL_WIDTH_DEFAULT + COL_WIDTH_STEP);
        assert_eq!(col_width(&tab, 0), COL_WIDTH_DEFAULT + COL_WIDTH_STEP);

        // Shrinking past the floor clamps at the minimum.
        let w = resize_col_width(&mut tab, 0, -1000);
        assert_eq!(w, COL_WIDTH_MIN);
        assert_eq!(col_width(&tab, 0), COL_WIDTH_MIN);

        // Growing past the ceiling clamps at the maximum.
        let w = resize_col_width(&mut tab, 0, 1000);
        assert_eq!(w, COL_WIDTH_MAX);
        assert_eq!(col_width(&tab, 0), COL_WIDTH_MAX);

        // Returning to the default drops the override entirely.
        set_col_width(&mut tab, 0, COL_WIDTH_DEFAULT);
        assert!(tab.col_widths.is_empty());
        assert_eq!(col_width(&tab, 0), COL_WIDTH_DEFAULT);
    }

    #[test]
    fn test_fitting_columns_accounts_for_spacing_and_width() {
        // 3 columns of 10 cells + 2 gaps = 32 fits in 32, not in 31.
        let widths = [10, 10, 10];
        assert_eq!(fitting_columns(&widths, 0, 32), 3);
        assert_eq!(fitting_columns(&widths, 0, 31), 2);

        // The offset window only counts the columns from `offset` on.
        assert_eq!(fitting_columns(&widths, 1, 21), 2);

        // An over-wide first column is clipped, never dropped.
        assert_eq!(fitting_columns(&[50], 0, 10), 1);
        assert_eq!(fitting_columns(&[50, 10], 0, 10), 1);

        // Empty input still reports one so the grid never renders zero.
        assert_eq!(fitting_columns(&[], 0, 80), 1);
    }

    #[test]
    fn test_visible_records_applies_filter_then_sort() {
        let mut tab = tab_with(
            &["id"],
            vec![
                record(vec![Value::Int(3)]),
                record(vec![Value::Int(1)]),
                record(vec![Value::Int(2)]),
            ],
        );
        tab.sort_keys = vec![(0, SortDir::Asc)];
        let ids: Vec<String> = visible_records(&tab)
            .iter()
            .map(|r| r.values[0].display_str())
            .collect();
        assert_eq!(ids, vec!["1", "2", "3"]);

        tab.sort_keys = vec![(0, SortDir::Desc)];
        let ids: Vec<String> = visible_records(&tab)
            .iter()
            .map(|r| r.values[0].display_str())
            .collect();
        assert_eq!(ids, vec!["3", "2", "1"]);
    }

    fn coll(name: &str) -> Collection {
        Collection {
            name: name.to_string(),
            estimated_row_count: None,
            estimated_size_bytes: None,
        }
    }

    /// Explorer with one expanded schema holding one of each object type.
    fn expanded_state() -> ExplorerState {
        let ns = Namespace("shop".to_string());
        let mut st = ExplorerState::new(vec![ns.clone()], crate::driver::Capabilities::all());
        st.tables.insert(ns.0.clone(), vec![coll("users"), coll("orders")]);
        st.views.insert(ns.0.clone(), vec![coll("active_users")]);
        st.routines.insert(ns.0.clone(), vec![coll("calc")]);
        st.tree_nodes[0].is_expanded = true;
        st.rebuild_tree_nodes();
        st
    }

    #[test]
    fn test_focusing_the_tree_reveals_it_when_collapsed() {
        // Ctrl+B hides the tree; anything that later hands focus back must
        // bring it on screen, or keys would go to a pane nobody can see.
        let mut st = expanded_state();
        st.tree_collapsed = true;
        st.focused_pane = FocusedPane::Workspace;

        st.focus_tree();
        assert!(!st.tree_collapsed, "tree must be revealed when focused");
        assert_eq!(st.focused_pane, FocusedPane::Tree);
    }

    #[test]
    fn test_tree_groups_objects_under_section_dividers() {
        let st = expanded_state();
        let kinds: Vec<String> = st
            .tree_nodes
            .iter()
            .map(|n| match &n.kind {
                TreeNodeKind::Database(d) => format!("db:{}", d.0),
                TreeNodeKind::Section(l, c) => format!("== {l} ({c})"),
                TreeNodeKind::Table(c, _, _) => format!("table:{}", c.name),
                TreeNodeKind::View(c) => format!("view:{}", c.name),
                TreeNodeKind::Routine(c) => format!("routine:{}", c.name),
                TreeNodeKind::Sequence(c) => format!("seq:{}", c.name),
            })
            .collect();

        assert_eq!(
            kinds,
            vec![
                "db:shop",
                "== Tables (2)",
                "table:users",
                "table:orders",
                "== Views (1)",
                "view:active_users",
                "== Routines (1)",
                "routine:calc",
            ]
        );
        // Sequences are empty here, so no divider is spent on them.
        assert!(!kinds.iter().any(|k| k.contains("Sequences")));
    }

    #[test]
    fn test_navigation_steps_over_section_dividers() {
        let st = expanded_state();
        // Walking down from the schema must land on a table, never a label.
        let mut i = 0;
        let mut visited = Vec::new();
        for _ in 0..8 {
            let next = st.next_selectable(i, 1);
            if next == i {
                break;
            }
            i = next;
            visited.push(i);
            assert!(
                st.tree_nodes[i].kind.is_selectable(),
                "navigation landed on a divider at {i}"
            );
        }
        // Every real object is reachable (2 tables + 1 view + 1 routine).
        assert_eq!(visited.len(), 4);

        // And back up again, still skipping labels.
        while st.next_selectable(i, -1) != i {
            i = st.next_selectable(i, -1);
            assert!(st.tree_nodes[i].kind.is_selectable());
        }
        assert_eq!(i, 0, "should walk all the way back to the schema row");
    }

    #[test]
    fn test_snap_to_selectable_never_parks_on_a_divider() {
        let st = expanded_state();
        // Index 1 is the "Tables" divider; a click or page jump there must
        // resolve to a real row.
        assert!(matches!(st.tree_nodes[1].kind, TreeNodeKind::Section(..)));
        let snapped = st.snap_to_selectable(1);
        assert!(st.tree_nodes[snapped].kind.is_selectable());
        // A row that is already fine is left alone.
        assert_eq!(st.snap_to_selectable(2), 2);
    }

    #[test]
    fn test_format_size() {
        assert_eq!(format_size(500), "500 B");
        assert_eq!(format_size(2048), "2.0 KB");
        assert_eq!(format_size(5 * 1024 * 1024), "5.0 MB");
        assert_eq!(format_size(2 * 1024 * 1024 * 1024), "2.0 GB");
        assert_eq!(format_size(0), "0 B");
    }

    #[test]
    fn test_compare_values_numeric() {
        use std::cmp::Ordering;
        // 10 < 2 numerically (not lexicographically).
        assert_eq!(
            compare_values(&Value::Int(10), &Value::Int(2)),
            Ordering::Greater
        );
        // Int vs Decimal cross-type.
        assert_eq!(
            compare_values(&Value::Int(2), &Value::Decimal("10.5".to_string())),
            Ordering::Less
        );
        // Float.
        assert_eq!(
            compare_values(&Value::Float(1.5), &Value::Float(1.25)),
            Ordering::Greater
        );
    }

    #[test]
    fn test_compare_values_null_sorts_first() {
        use std::cmp::Ordering;
        assert_eq!(compare_values(&Value::Null, &Value::Int(1)), Ordering::Less);
        assert_eq!(compare_values(&Value::Int(1), &Value::Null), Ordering::Greater);
        assert_eq!(compare_values(&Value::Null, &Value::Null), Ordering::Equal);
    }

    #[test]
    fn test_compare_records_respects_direction() {
        use crate::driver::Value;
        let a = record(vec![Value::Int(1)]);
        let b = record(vec![Value::Int(2)]);
        assert_eq!(compare_records(&a, &b, 0, SortDir::Asc), std::cmp::Ordering::Less);
        assert_eq!(compare_records(&a, &b, 0, SortDir::Desc), std::cmp::Ordering::Greater);
    }

    #[test]
    fn test_build_filter_modal_defaults_when_no_active_filter() {
        let tab = tab_with(&["id", "status"], vec![record(vec![Value::Int(1), Value::String("paid".to_string())])]);
        let ops: &'static [FilterOp] = &[FilterOp::Eq, FilterOp::Gt, FilterOp::IsNull];
        let modal = build_filter_modal(ops, &tab).expect("driver supports filtering");
        assert_eq!(modal.columns, vec!["id".to_string(), "status".to_string()]);
        assert_eq!(modal.operators, ops.to_vec());
        assert_eq!(modal.column_idx, 0);
        assert_eq!(modal.op_idx, 0);
        assert_eq!(&*modal.value, "");
    }

    #[test]
    fn test_build_filter_modal_none_when_driver_has_no_operators() {
        let tab = tab_with(&["id"], vec![]);
        assert!(build_filter_modal(&[], &tab).is_none());
    }

    #[test]
    fn test_build_filter_modal_preselects_active_row_filter() {
        let mut tab = tab_with(&["id", "status"], vec![]);
        tab.row_filter = Some(RowFilter {
            column: "status".to_string(),
            op: FilterOp::Ne,
            value: "pending".to_string(),
        });
        let ops: &'static [FilterOp] = &[FilterOp::Eq, FilterOp::Ne];
        let modal = build_filter_modal(ops, &tab).expect("driver supports filtering");
        assert_eq!(modal.column_idx, 1);
        assert_eq!(modal.op_idx, 1);
        assert_eq!(&*modal.value, "pending");
    }

    // ---- Create-table form state ----

    fn table_form() -> CreateTableModalState {
        CreateTableModalState::new(
            Namespace("public".to_string()),
            "PostgreSQL 15".to_string(),
            String::new(),
        )
    }

    #[test]
    fn test_create_table_form_cell_walk_skips_len_for_unsized_types() {
        let mut m = table_form();
        // From the table-name field, Tab lands on the first column's name.
        m.next_cell();
        assert_eq!((m.focus_row, m.focus_col), (1, 0));
        // Default type (integer, unsized): type cell → nullable, skipping len.
        m.next_cell();
        assert_eq!((m.focus_row, m.focus_col), (1, 1));
        m.next_cell();
        assert_eq!((m.focus_row, m.focus_col), (1, 3));
        // Walk off the last cell of the last row → wrap to the table name.
        while !(m.focus_row == 0 && m.focus_col == 0) {
            m.next_cell();
        }
        // Shift+Tab from the table name wraps to the last row's first cell...
        m.prev_cell();
        assert_eq!((m.focus_row, m.focus_col), (m.columns.len(), 0));
    }

    #[test]
    fn test_create_table_form_sized_type_gains_len_cell() {
        let mut m = table_form();
        m.focus_row = 1;
        m.focus_col = 1;
        // Cycle to `varchar` (sized) → the length cell appears in the walk.
        let types = m.types();
        let varchar_idx = types.iter().position(|t| t.sized).unwrap();
        m.columns[0].type_idx = varchar_idx;
        m.next_cell();
        assert_eq!((m.focus_row, m.focus_col), (1, 2));
    }

    #[test]
    fn test_create_table_form_add_remove_reorder() {
        let mut m = table_form();
        m.add_column();
        assert_eq!(m.columns.len(), 2);
        m.add_column();
        assert_eq!(m.columns.len(), 3);
        // Focus is on the freshly added (last) row; move it up twice.
        m.columns[2].name = TextInput::new("c");
        m.reorder_column(-1);
        m.reorder_column(-1);
        assert_eq!(&*m.columns[0].name, "c");
        assert_eq!(m.focus_row, 1);
        // Reorder past the top is a no-op.
        m.reorder_column(-1);
        assert_eq!(&*m.columns[0].name, "c");
        // Drop the focused row; the last row can never be dropped.
        m.remove_column();
        assert_eq!(m.columns.len(), 2);
        m.remove_column();
        assert_eq!(m.columns.len(), 1);
        m.remove_column();
        assert_eq!(m.columns.len(), 1);
    }

    #[test]
    fn test_create_table_form_preview_flows_into_generator() {
        let mut m = table_form();
        // Incomplete form → no SQL.
        assert!(m.sql_preview().is_none());
        m.table_name = TextInput::new("t");
        m.columns[0].name = TextInput::new("id");
        m.columns[0].nullable = false;
        m.columns[0].primary_key = true;
        let sql = m.sql_preview().unwrap();
        assert_eq!(
            sql,
            "CREATE TABLE \"public\".\"t\" (\"id\" integer NOT NULL PRIMARY KEY);"
        );
    }

    #[test]
    fn test_create_database_preview() {
        let mut m = CreateDatabaseModalState {
            name: TextInput::default(),
            driver_name: "MySQL 8.0".to_string(),
        };
        assert!(m.sql_preview().is_none());
        m.name = TextInput::new("analytics");
        assert_eq!(
            m.sql_preview().as_deref(),
            Some("CREATE DATABASE `analytics`;")
        );
    }
}


#[cfg(test)]
mod ddl_popup_scroll_tests {
    use super::ddl_popup_max_scroll;

    #[test]
    fn short_ddl_never_scrolls() {
        assert_eq!(ddl_popup_max_scroll("CREATE TABLE t (id int)"), 0);
    }

    #[test]
    fn long_ddl_scrolls_to_the_overflow() {
        let ddl: String = (0..30)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        // 30 lines minus the 22-line viewport leaves 8 scrollable lines.
        assert_eq!(ddl_popup_max_scroll(&ddl), 8);
    }
}
