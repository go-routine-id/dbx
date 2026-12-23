//! Multi-format export engine for tabular data.
//! Supports exporting datasets to CSV (RFC 4180), formatted JSON, and SQL INSERT scripts.

use std::path::{Path, PathBuf};
use anyhow::{Context, Result};
use serde_json::{Map, Value as JsonValue};

use crate::clipboard::value_to_json;
use crate::driver::{Record, Value};
use crate::sql::{QuoteStyle, quote_ident, quote_style_for, render_text_sql};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportFormat {
    Csv,
    Json,
    SqlInsert,
    SqlDump,
    Xlsx,
}

impl ExportFormat {
    pub const ALL: [ExportFormat; 5] = [
        ExportFormat::Csv,
        ExportFormat::Json,
        ExportFormat::SqlInsert,
        ExportFormat::SqlDump,
        ExportFormat::Xlsx,
    ];

    pub fn name(&self) -> &'static str {
        match self {
            ExportFormat::Csv => "CSV",
            ExportFormat::Json => "JSON",
            ExportFormat::SqlInsert => "SQL INSERT",
            ExportFormat::SqlDump => "SQL dump (DDL + INSERTs)",
            ExportFormat::Xlsx => "Excel (xlsx)",
        }
    }

    pub fn extension(&self) -> &'static str {
        match self {
            ExportFormat::Csv => "csv",
            ExportFormat::Json => "json",
            ExportFormat::SqlInsert => "sql",
            ExportFormat::SqlDump => "sql",
            ExportFormat::Xlsx => "xlsx",
        }
    }
}

/// The table SQL exports write to, in the syntax of the database the data
/// came from.
pub struct SqlTarget<'a> {
    pub table: &'a str,
    /// `None` for a console result, which has no source table.
    pub namespace: Option<&'a str>,
    /// `DriverInfo::name`.
    pub driver_name: &'a str,
    /// Computed columns, left out of the INSERTs.
    pub generated: &'a [String],
    /// PostgreSQL refuses a given id for `GENERATED ALWAYS AS IDENTITY`
    /// unless the INSERT says so.
    pub always_identity: bool,
}

impl SqlTarget<'_> {
    /// Quoted name, with its schema where that is how the driver's own
    /// `CREATE TABLE` names it. MySQL and SQLite leave it out, so a dump can
    /// be loaded into another database.
    fn quoted(&self) -> String {
        let table = quote_ident(self.table, self.driver_name);
        let qualify = !self.is("mysql") && !self.is("sqlite");
        match self.namespace.filter(|_| qualify) {
            Some(ns) => format!("{}.{table}", quote_ident(ns, self.driver_name)),
            None => table,
        }
    }

    fn is(&self, driver: &str) -> bool {
        self.driver_name.to_lowercase().contains(driver)
    }

    /// A line break in the name would end the comment.
    fn header(&self) -> String {
        let name = self.quoted().replace(['\n', '\r'], " ");
        format!("-- Exported by dbx ({})\n-- Table: {name}\n\n", self.driver_name)
    }

    fn inserts(&self, columns: &[String], records: &[Record]) -> String {
        let table = self.quoted();
        let written: Vec<usize> = (0..columns.len())
            .filter(|&i| !self.generated.contains(&columns[i]))
            .collect();
        let columns = written
            .iter()
            .map(|&i| quote_ident(&columns[i], self.driver_name))
            .collect::<Vec<_>>()
            .join(", ");
        let overriding = if self.always_identity {
            " OVERRIDING SYSTEM VALUE"
        } else {
            ""
        };
        records
            .iter()
            .map(|rec| {
                let values = written
                    .iter()
                    .map(|&i| self.literal(rec.values.get(i).unwrap_or(&Value::Null)))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("INSERT INTO {table} ({columns}){overriding} VALUES ({values});\n")
            })
            .collect()
    }

    fn literal(&self, val: &Value) -> String {
        let text = |t: &str| render_text_sql(t, self.driver_name);
        let sql_server = quote_style_for(self.driver_name) == QuoteStyle::Bracket;
        match val {
            Value::Null => "NULL".to_string(),
            // SQL Server has no boolean literal.
            Value::Bool(b) if sql_server => u8::from(*b).to_string(),
            Value::Bool(b) => if *b { "TRUE" } else { "FALSE" }.to_string(),
            Value::Int(n) => n.to_string(),
            Value::UInt(u) => u.to_string(),
            // `{:?}` keeps `25.0` a float instead of turning it into `25`.
            Value::Float(f) if f.is_finite() => format!("{f:?}"),
            Value::Float(f) if self.is("sqlite") && f.is_infinite() => {
                if *f > 0.0 { "9e999" } else { "-9e999" }.to_string()
            }
            Value::Float(f) => text(&f.to_string()),
            Value::Decimal(s) => s.clone(),
            Value::Bytes(b) => {
                let hex: String = b.iter().map(|byte| format!("{byte:02X}")).collect();
                if self.is("postgres") {
                    format!("'\\x{hex}'")
                } else if sql_server {
                    format!("0x{hex}")
                } else if self.is("clickhouse") {
                    format!("unhex('{hex}')")
                } else {
                    format!("X'{hex}'")
                }
            }
            Value::String(_) | Value::Json(_) | Value::DateTime(_) => {
                let shown = val.display_str();
                // Without N, SQL Server squeezes the text into the code page.
                let prefix = if sql_server && !shown.is_ascii() { "N" } else { "" };
                format!("{prefix}{}", text(&shown))
            }
        }
    }

    /// PostgreSQL drops a serial column's sequence together with the table,
    /// but the DDL still names it. Returns the statements that recreate the
    /// sequences before the table, and those that move them past the data.
    fn sequences(&self, ddl: &str) -> (String, String) {
        let (mut before, mut after) = (String::new(), String::new());
        if !self.is("postgres") {
            return (before, after);
        }
        let table = self.quoted();
        let mut advance = |sequence: &str, column: &str| {
            after.push_str(&format!(
                "SELECT setval({sequence}, COALESCE(MAX({column}), 1), MAX({column}) IS NOT NULL) FROM {table};\n"
            ));
        };
        for line in ddl.lines().map(str::trim) {
            let Some(name) = leading_ident(line) else {
                continue;
            };
            let column = quote_ident(&name, self.driver_name);
            if line.contains(" AS IDENTITY") {
                let text = |t: &str| render_text_sql(t, self.driver_name);
                advance(
                    &format!("pg_get_serial_sequence({}, {})", text(&table), text(&name)),
                    &column,
                );
            } else if let Some((_, default)) = line.split_once(" DEFAULT nextval('")
                && let Some((sequence, _)) = default.split_once("'::regclass)")
            {
                before.push_str(&format!(
                    "CREATE SEQUENCE IF NOT EXISTS {};\n",
                    sequence.replace("''", "'")
                ));
                advance(&format!("'{sequence}'"), &column);
            }
        }
        (before, after)
    }
}

/// The identifier a column definition starts with, unquoted.
fn leading_ident(line: &str) -> Option<String> {
    let quote = line.chars().next()?;
    if !matches!(quote, '"' | '`') {
        return line.split_whitespace().next().map(str::to_string);
    }
    let mut name = String::new();
    let mut rest = line[1..].chars().peekable();
    while let Some(c) = rest.next() {
        if c == quote && rest.next_if_eq(&quote).is_none() {
            return Some(name);
        }
        name.push(c);
    }
    None
}

/// The table an export reads, as its tab shows it.
#[derive(Clone, Debug)]
pub struct ExportSource {
    pub table: crate::driver::CollectionRef,
    pub filter: Option<crate::driver::RowFilter>,
    pub is_view: bool,
    /// Headers for when there are no rows to take them from.
    pub columns: Vec<String>,
}

/// One export, with everything it needs to run in the background.
pub struct ExportJob {
    pub driver: std::sync::Arc<dyn crate::driver::Driver>,
    pub format: ExportFormat,
    pub path: String,
    /// `None` exports `result` instead.
    pub source: Option<ExportSource>,
    pub result: Option<(Vec<String>, Vec<Record>)>,
}

pub struct Exporter;

impl Exporter {
    /// Formats dataset as RFC 4180 CSV
    pub fn format_csv(columns: &[String], records: &[Record]) -> String {
        let mut out = String::new();

        // Header line
        let header = columns
            .iter()
            .map(|c| escape_csv_field(c))
            .collect::<Vec<_>>()
            .join(",");
        out.push_str(&header);
        out.push('\n');

        // Data lines
        for rec in records {
            let row_str = rec
                .values
                .iter()
                .map(|val| match val {
                    // NULL is an empty field, an empty string a quoted one,
                    // so importing the file gives both back.
                    Value::Null => String::new(),
                    Value::String(text) if text.is_empty() => "\"\"".to_string(),
                    _ => escape_csv_field(&val.display_str()),
                })
                .collect::<Vec<_>>()
                .join(",");
            out.push_str(&row_str);
            out.push('\n');
        }

        out
    }

    /// Formats dataset as an array of JSON objects
    pub fn format_json(columns: &[String], records: &[Record]) -> Result<String> {
        let mut rows = Vec::with_capacity(records.len());

        for rec in records {
            let mut map = Map::new();
            for (i, col) in columns.iter().enumerate() {
                let val = rec.values.get(i).unwrap_or(&Value::Null);
                map.insert(col.clone(), value_to_json(val));
            }
            rows.push(JsonValue::Object(map));
        }

        serde_json::to_string_pretty(&JsonValue::Array(rows))
            .context("failed to serialize export dataset to JSON")
    }

    /// Formats dataset as `INSERT INTO ...` statements for the source database
    pub fn format_sql_insert(
        target: &SqlTarget,
        columns: &[String],
        records: &[Record],
    ) -> String {
        let mut out = target.header();
        if records.is_empty() || columns.is_empty() {
            out.push_str("-- No records to export\n");
        } else {
            out.push_str(&target.inserts(columns, records));
        }
        out
    }

    /// Formats dataset as a restorable dump: the table's DDL followed by one
    /// INSERT per row. `Err` says why there is no structure in it: the DDL
    /// comes with a `DROP TABLE`, which must not go with partial data.
    pub fn format_sql_dump(
        target: &SqlTarget,
        ddl: Result<&str, &str>,
        columns: &[String],
        records: &[Record],
    ) -> String {
        let mut out = target.header();
        let mut after_data = String::new();
        match ddl.map(str::trim_end) {
            Ok(ddl) => {
                let (before, after) = target.sequences(ddl);
                after_data = after;
                out.push_str("-- Structure\n");
                out.push_str(&format!("DROP TABLE IF EXISTS {};\n", target.quoted()));
                out.push_str(&before);
                out.push_str(ddl);
                if !ddl.ends_with(';') {
                    out.push(';');
                }
                out.push_str("\n\n-- Data\n");
            }
            Err(reason) => {
                let reason = reason.replace(['\n', '\r'], " ");
                out.push_str(&format!("-- No structure ({reason}): INSERTs only\n\n"));
            }
        }
        if records.is_empty() || columns.is_empty() {
            out.push_str("-- No records to export\n");
        } else {
            out.push_str(&target.inserts(columns, records));
        }
        out.push_str(&after_data);
        out
    }

    /// Formats the dataset as an Excel workbook (one sheet named `Data`).
    /// Numbers and booleans become real Excel cells; everything else is text.
    pub fn format_xlsx(columns: &[String], records: &[Record]) -> Result<Vec<u8>> {
        let mut workbook = rust_xlsxwriter::Workbook::new();
        let sheet = workbook.add_worksheet().set_name("Data")?;

        for (i, col) in columns.iter().enumerate() {
            sheet.write_string(0, i as u16, col)?;
        }
        for (r, rec) in records.iter().enumerate() {
            let row = (r + 1) as u32;
            for (c, val) in rec.values.iter().enumerate() {
                let col = c as u16;
                match val {
                    Value::Null => {}
                    Value::Bool(b) => {
                        sheet.write_boolean(row, col, *b)?;
                    }
                    Value::Int(n) => {
                        sheet.write_number(row, col, *n as f64)?;
                    }
                    Value::UInt(u) => {
                        sheet.write_number(row, col, *u as f64)?;
                    }
                    Value::Float(f) => {
                        sheet.write_number(row, col, *f)?;
                    }
                    // Decimal/DateTime/Json stay text: a float round-trip or a
                    // locale-dependent date parse would corrupt the value.
                    other => {
                        sheet.write_string(row, col, &other.display_str())?;
                    }
                }
            }
        }

        workbook
            .save_to_buffer()
            .context("failed to build the xlsx workbook")
    }

    /// Build the file for `job` and write it; returns the row count and path.
    pub async fn run(job: ExportJob) -> Result<(usize, PathBuf)> {
        let drv = &job.driver;
        let (columns, records) = match (&job.source, job.result) {
            (Some(source), _) => {
                // The whole table in one statement. Page by page would skip
                // or repeat rows: without an ORDER BY the server may return
                // them in a different order each time.
                let all = crate::driver::Page {
                    offset: 0,
                    limit: i64::MAX as u64,
                    filter: source.filter.clone(),
                };
                let page = drv.records(&source.table, all).await?;
                let columns = if page.columns.is_empty() {
                    source.columns.clone()
                } else {
                    page.columns
                };
                (columns, page.records)
            }
            (None, result) => result.context("no dataset available for export")?,
        };

        let info = drv.info();
        let table = job.source.as_ref().map(|s| &s.table);
        // Only a real table has DDL and generated columns to ask for.
        let is_sql = drv.console_dialect().is_sql();
        let wants_sql = matches!(job.format, ExportFormat::SqlInsert | ExportFormat::SqlDump);
        let mut generated = Vec::new();
        let mut ddl = Err("not a table".to_string());
        if let Some(source) = job.source.as_ref().filter(|s| wants_sql && !s.is_view) {
            generated = drv.generated_columns(&source.table).await?;
            ddl = drv
                .definition(&source.table)
                .await
                .map_err(|e| format!("could not be read: {e:#}"));
        }
        let target = SqlTarget {
            generated: &generated,
            always_identity: info.name == "PostgreSQL"
                && ddl.as_ref().is_ok_and(|d| d.contains(" GENERATED ALWAYS AS IDENTITY")),
            table: table.map_or("query_result", |t| t.name.as_str()),
            namespace: table.map(|t| t.namespace.0.as_str()),
            // Redis and MongoDB have no SQL of their own; their exports stay
            // MySQL-flavoured.
            driver_name: if is_sql { &info.name } else { "MySQL" },
        };
        let bytes = match job.format {
            ExportFormat::Csv => Self::format_csv(&columns, &records).into_bytes(),
            ExportFormat::Json => Self::format_json(&columns, &records)?.into_bytes(),
            ExportFormat::Xlsx => Self::format_xlsx(&columns, &records)?,
            ExportFormat::SqlInsert => {
                Self::format_sql_insert(&target, &columns, &records).into_bytes()
            }
            ExportFormat::SqlDump => {
                let ddl = match &job.source {
                    None => Err("a query result".to_string()),
                    Some(s) if s.filter.is_some() => Err("only the filtered rows".to_string()),
                    Some(s) if s.is_view => Err("a view".to_string()),
                    Some(_) => ddl,
                };
                let ddl = ddl.as_deref().map_err(String::as_str);
                Self::format_sql_dump(&target, ddl, &columns, &records).into_bytes()
            }
        };
        let path = Self::save_bytes_to_file(&job.path, &bytes)?;
        Ok((records.len(), path))
    }

    /// Expands `~` to the user's home directory and writes content to disk
    pub fn save_to_file(path_str: &str, content: &str) -> Result<PathBuf> {
        let resolved_path = resolve_path(path_str)?;

        if let Some(parent) = resolved_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create parent directories for {:?}", parent))?;
        }

        std::fs::write(&resolved_path, content)
            .with_context(|| format!("failed to write exported data to {:?}", resolved_path))?;

        Ok(resolved_path)
    }

    /// Same as [`save_to_file`] but for binary payloads (xlsx).
    pub fn save_bytes_to_file(path_str: &str, content: &[u8]) -> Result<PathBuf> {
        let resolved_path = resolve_path(path_str)?;

        if let Some(parent) = resolved_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create parent directories for {:?}", parent))?;
        }

        std::fs::write(&resolved_path, content)
            .with_context(|| format!("failed to write exported data to {:?}", resolved_path))?;

        Ok(resolved_path)
    }
}

/// Escapes a field for CSV format per RFC 4180
fn escape_csv_field(field: &str) -> String {
    if field.contains(',') || field.contains('"') || field.contains('\n') || field.contains('\r') {
        let escaped = field.replace('"', "\"\"");
        format!("\"{escaped}\"")
    } else {
        field.to_string()
    }
}

/// Resolves user home directory `~` or relative paths into an absolute PathBuf
pub fn resolve_path(path_str: &str) -> Result<PathBuf> {
    let path = Path::new(path_str);
    if path.starts_with("~") {
        let home = dirs::home_dir().context("could not determine user home directory")?;
        let sub = path.strip_prefix("~").unwrap_or(path);
        Ok(home.join(sub))
    } else {
        Ok(std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf()))
    }
}

/// Parse a CSV string into rows of fields, honouring double-quoted fields
/// (quotes, commas and doubled `""` inside quotes), multi-line quoted
/// fields (RFC 4180), UTF-8 BOM and CRLF. Rows without any value are skipped.
/// `None` is a field with nothing in it; a quoted empty one is `Some("")`.
pub fn parse_csv(content: &str) -> Vec<Vec<Option<String>>> {
    fn take(field: &mut String, quoted: &mut bool) -> Option<String> {
        let present = std::mem::take(quoted) || !field.is_empty();
        let text = std::mem::take(field);
        present.then_some(text)
    }
    let content = content.trim_start_matches('\u{feff}');
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut quoted = false;

    let mut chars = content.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    field.push('"');
                    chars.next();
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(c);
            }
            continue;
        }
        match c {
            '"' => {
                in_quotes = true;
                quoted = true;
            }
            ',' => row.push(take(&mut field, &mut quoted)),
            '\n' => {
                row.push(take(&mut field, &mut quoted));
                // Taken even when blank, or its empty field would shift the
                // next row by one column.
                let done = std::mem::take(&mut row);
                if done.iter().any(Option::is_some) {
                    rows.push(done);
                }
            }
            '\r' => {} // CRLF: drop the CR
            _ => field.push(c),
        }
    }
    // Last line (no trailing newline).
    if !field.is_empty() || quoted || !row.is_empty() {
        row.push(take(&mut field, &mut quoted));
        if row.iter().any(Option::is_some) {
            rows.push(row);
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn some(text: &str) -> Option<String> {
        Some(text.to_string())
    }

    #[test]
    fn test_csv_round_trip_keeps_null_and_empty_string_apart() {
        let cols = ["a", "b"].map(String::from);
        let recs = [Record { values: vec![Value::Null, Value::String(String::new())] }];
        let rows = parse_csv(&Exporter::format_csv(&cols, &recs));
        assert_eq!(rows[1], [None, some("")]);
    }

    #[test]
    fn test_parse_csv_blank_line_does_not_shift_the_next_row() {
        let rows = parse_csv("a,b\n1,2\n\n3,4\n");
        assert_eq!(rows, [["a", "b"], ["1", "2"], ["3", "4"]].map(|r| r.map(some)));
    }

    #[test]
    fn test_parse_csv_basic() {
        let rows = parse_csv("a,b,c\n1,2,3\n");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], vec![some("a"), some("b"), some("c")]);
        assert_eq!(rows[1], vec![some("1"), some("2"), some("3")]);
    }

    #[test]
    fn test_parse_csv_quoted_fields() {
        // Commas and quotes inside double-quoted fields survive.
        let rows = parse_csv("\"a,b\",\"say \"\"hi\"\"\"\nx,y\n");
        assert_eq!(rows[0], vec![some("a,b"), some("say \"hi\"")]);
        // Blank lines skipped.
        assert_eq!(parse_csv("a\n\nb\n").len(), 2);
    }

    #[test]
    fn test_parse_csv_multiline_bom_crlf() {
        // UTF-8 BOM stripped from the first header cell.
        let rows = parse_csv("\u{feff}id,name\n1,x\n");
        assert_eq!(rows[0][0], some("id"));

        // RFC 4180 multi-line quoted field survives as one field.
        let rows = parse_csv("a,b\nx,\"line1\nline2\"\n");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1][1], some("line1\nline2"));

        // CRLF handled.
        let rows = parse_csv("a,b\r\n1,2\r\n");
        assert_eq!(rows[1], vec![some("1"), some("2")]);
    }

    #[test]
    fn test_csv_export_escaping() {
        let cols = vec!["id".to_string(), "notes".to_string(), "city".to_string()];
        let recs = vec![
            Record {
                values: vec![
                    Value::Int(1),
                    Value::String("Line 1\nLine 2 with \"quotes\"".to_string()),
                    Value::String("New York, NY".to_string()),
                ],
            },
            Record {
                values: vec![
                    Value::Int(2),
                    Value::Null,
                    Value::String("Tokyo".to_string()),
                ],
            },
        ];

        let csv = Exporter::format_csv(&cols, &recs);
        assert!(csv.starts_with("id,notes,city\n"));
        assert!(csv.contains("\"Line 1\nLine 2 with \"\"quotes\"\"\""));
        assert!(csv.contains("\"New York, NY\""));
        assert!(csv.contains("2,,Tokyo"));
    }

    fn target<'a>(driver_name: &'a str, table: &'a str) -> SqlTarget<'a> {
        SqlTarget { table, namespace: Some("shop"), driver_name, generated: &[], always_identity: false }
    }

    #[test]
    fn test_sql_insert_follows_the_source_database() {
        let cols = ["a", "b", "c", "d"].map(String::from);
        let recs = [Record {
            values: vec![
                Value::String("C:\\é".to_string()),
                Value::Bool(true),
                Value::Bytes(vec![0xAB, 1]),
                Value::Float(25.0),
            ],
        }];
        for (driver, want) in [
            ("MySQL", r"INSERT INTO `t` (`a`, `b`, `c`, `d`) VALUES ('C:\\é', TRUE, X'AB01', 25.0);"),
            ("SQLite", r"INSERT INTO `t` (`a`, `b`, `c`, `d`) VALUES ('C:\é', TRUE, X'AB01', 25.0);"),
            (
                "PostgreSQL",
                r#"INSERT INTO "shop"."t" ("a", "b", "c", "d") VALUES ('C:\é', TRUE, '\xAB01', 25.0);"#,
            ),
            (
                "SQL Server",
                r"INSERT INTO [shop].[t] ([a], [b], [c], [d]) VALUES (N'C:\é', 1, 0xAB01, 25.0);",
            ),
            (
                "ClickHouse",
                r"INSERT INTO `shop`.`t` (`a`, `b`, `c`, `d`) VALUES ('C:\\é', TRUE, unhex('AB01'), 25.0);",
            ),
        ] {
            let sql = Exporter::format_sql_insert(&target(driver, "t"), &cols, &recs);
            assert_eq!(sql.lines().last(), Some(want), "{driver}");
        }
    }

    #[test]
    fn test_postgres_dump_recreates_serial_sequences() {
        let ddl = "CREATE TABLE \"shop\".\"t\" (\n    \"id\" INT4 NOT NULL DEFAULT nextval('t_id_seq'::regclass)\n);";
        let recs = [Record { values: vec![Value::Int(7)] }];
        let dump = Exporter::format_sql_dump(
            &target("PostgreSQL", "t"),
            Ok(ddl),
            &["id".to_string()],
            &recs,
        );
        let at = |text: &str| dump.find(text).unwrap_or_else(|| panic!("no {text} in {dump}"));
        assert!(at("DROP TABLE") < at("CREATE SEQUENCE IF NOT EXISTS t_id_seq;"));
        assert!(at("CREATE SEQUENCE") < at("CREATE TABLE"));
        assert!(at("VALUES (7)") < at("SELECT setval('t_id_seq', COALESCE(MAX(\"id\"), 1)"));
    }

    #[test]
    fn test_postgres_dump_handles_identity_and_generated_columns() {
        let ddl = "CREATE TABLE shop.t (\n    id integer NOT NULL GENERATED ALWAYS AS IDENTITY,\n    \"Dbl\" integer GENERATED ALWAYS AS ((id * 2)) STORED\n);";
        let recs = [Record { values: vec![Value::Int(7), Value::Int(14)] }];
        let cols = ["id", "Dbl"].map(String::from);
        let dump = Exporter::format_sql_dump(
            &SqlTarget { generated: &cols[1..], always_identity: true, ..target("PostgreSQL", "t") },
            Ok(ddl),
            &cols,
            &recs,
        );
        assert!(dump.contains(r#"("id") OVERRIDING SYSTEM VALUE VALUES (7);"#), "{dump}");
        assert!(dump.contains(r#"setval(pg_get_serial_sequence('"shop"."t"', 'id')"#), "{dump}");
    }

    #[test]
    fn test_sql_insert_export() {
        let cols = vec!["id".to_string(), "username".to_string(), "is_admin".to_string()];
        let recs = vec![
            Record {
                values: vec![
                    Value::Int(100),
                    Value::String("O'Connor".to_string()),
                    Value::Bool(true),
                ],
            },
        ];

        let sql = Exporter::format_sql_insert(&target("MySQL", "users"), &cols, &recs);
        assert!(sql.contains("INSERT INTO `users` (`id`, `username`, `is_admin`) VALUES (100, 'O''Connor', TRUE);"));
    }

    #[test]
    fn test_sql_dump_includes_ddl_and_inserts() {
        let cols = vec!["id".to_string()];
        let recs = vec![Record { values: vec![Value::Int(1)] }];
        let dump = Exporter::format_sql_dump(
            &target("MySQL", "users"),
            Ok("CREATE TABLE `users` (`id` int)"),
            &cols,
            &recs,
        );
        assert!(dump.contains("DROP TABLE IF EXISTS `users`;"));
        // A DDL without its terminating semicolon gets one.
        assert!(dump.contains("CREATE TABLE `users` (`id` int);\n"));
        assert!(dump.contains("INSERT INTO `users` (`id`) VALUES (1);"));

        // A DDL already ending in `;` is left alone.
        let dump = Exporter::format_sql_dump(&target("MySQL", "users"), Ok("CREATE TABLE t (id int);"), &cols, &recs);
        assert!(dump.contains("CREATE TABLE t (id int);\n"));
        assert!(!dump.contains(";;"));
    }

    #[test]
    fn test_sql_dump_without_ddl_falls_back_to_inserts() {
        let cols = vec!["id".to_string()];
        let recs = vec![Record { values: vec![Value::Int(1)] }];
        let dump = Exporter::format_sql_dump(&target("MySQL", "query_result"), Err("a query result"), &cols, &recs);
        assert!(dump.contains("No structure (a query result)"));
        assert!(dump.contains("INSERT INTO `query_result` (`id`) VALUES (1);"));
        assert!(!dump.contains("DROP TABLE"));
    }

    #[test]
    fn test_xlsx_export_produces_a_workbook() {
        let cols = vec!["id".to_string(), "name".to_string(), "active".to_string()];
        let recs = vec![Record {
            values: vec![
                Value::Int(7),
                Value::String("ada".to_string()),
                Value::Bool(true),
            ],
        }];
        // An xlsx is a zip container — the magic bytes prove the writer ran.
        let bytes = Exporter::format_xlsx(&cols, &recs).unwrap();
        assert!(bytes.len() > 4);
        assert_eq!(&bytes[..2], b"PK");
    }
}
