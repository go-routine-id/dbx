//! Multi-format export engine for tabular data.
//! Supports exporting datasets to CSV (RFC 4180), formatted JSON, and SQL INSERT scripts.

use std::io::{BufWriter, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use anyhow::{Context, Result, bail};
use rust_xlsxwriter::{Workbook, Worksheet};
use serde_json::{Map, Value as JsonValue};

use crate::clipboard::value_to_json;
use crate::driver::{Record, RowMessage, RowSink, Value};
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
    pub driver: Arc<dyn crate::driver::Driver>,
    pub format: ExportFormat,
    pub path: String,
    /// `None` exports `result` instead.
    pub source: Option<ExportSource>,
    pub result: Option<(Vec<String>, Vec<Record>)>,
    pub progress: Arc<ExportProgress>,
}

/// What a running export and the screen tell each other.
#[derive(Default)]
pub struct ExportProgress {
    /// Rows written so far.
    pub rows: AtomicUsize,
    /// Set to stop; the file is then left as it was.
    pub cancelled: AtomicBool,
}

/// A writer that fails once the export is cancelled, which also stops the
/// long final step of an xlsx.
struct CancellableWriter<'a, W> {
    inner: W,
    progress: &'a ExportProgress,
}

impl<W: Write> Write for CancellableWriter<'_, W> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if self.progress.cancelled.load(Ordering::Relaxed) {
            return Err(std::io::Error::other("cancelled"));
        }
        self.inner.write(data)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl<W: Seek> Seek for CancellableWriter<'_, W> {
    fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(to)
    }
}

pub struct Exporter;

impl Exporter {
    /// Build the file for `job` and write it; returns the row count and path.
    ///
    /// The rows go straight from the driver into the file, so only a few are
    /// in memory at any time.
    pub async fn run(job: ExportJob) -> Result<(usize, PathBuf)> {
        let ExportJob { driver, format, path, source, result, progress } = job;
        if source.is_none() && result.is_none() {
            bail!("no dataset available for export");
        }
        let info = driver.info();
        // Only a real table has DDL and generated columns to ask for.
        let wants_sql = matches!(format, ExportFormat::SqlInsert | ExportFormat::SqlDump);
        let mut generated = Vec::new();
        let mut ddl = Err("a query result".to_string());
        let mut always_identity = false;
        if let Some(source) = &source {
            ddl = Err("a view".to_string());
            if wants_sql && !source.is_view {
                generated = driver.generated_columns(&source.table).await?;
                ddl = driver
                    .definition(&source.table)
                    .await
                    .map_err(|e| format!("could not be read: {e:#}"));
                always_identity = info.name == "PostgreSQL"
                    && ddl.as_ref().is_ok_and(|d| d.contains(" GENERATED ALWAYS AS IDENTITY"));
            }
            if source.filter.is_some() {
                ddl = Err("only the filtered rows".to_string());
            }
        }
        // Redis and MongoDB have no SQL of their own; their exports stay
        // MySQL-flavoured.
        let driver_name = if driver.console_dialect().is_sql() {
            info.name
        } else {
            "MySQL".to_string()
        };

        let (mut sink, rows) = RowSink::channel();
        let table = source.clone();
        let writer = tokio::task::spawn_blocking(move || {
            let target = SqlTarget {
                table: table.as_ref().map_or("query_result", |s| s.table.name.as_str()),
                namespace: table.as_ref().map(|s| s.table.namespace.0.as_str()),
                driver_name: &driver_name,
                generated: &generated,
                always_identity,
            };
            let ddl = ddl.as_deref().map_err(String::as_str);
            let columns = table.as_ref().map(|s| s.columns.clone()).unwrap_or_default();
            write_file(&path, format, &target, ddl, columns, rows, &progress)
        });
        let sent = async {
            match (&source, result) {
                (Some(source), _) => {
                    driver
                        .stream_records(&source.table, source.filter.as_ref(), &mut sink)
                        .await?;
                }
                (None, Some((columns, records))) => {
                    sink.columns(columns).await?;
                    for record in records {
                        sink.row(record).await?;
                    }
                }
                (None, None) => {}
            }
            sink.finish().await
        }
        .await;
        // When the writer fails, `sent` only says that nobody is listening.
        let written = writer.await.context("the export stopped unexpectedly")??;
        sent?;
        written.context("the export was cut short")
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
}

/// Write everything from `rows` to `path`. The data goes to a temporary file
/// next to it that takes its place once complete, so a failed export leaves
/// neither half a file nor a damaged older one. `None` when `rows` ended
/// early.
fn write_file(
    path: &str,
    format: ExportFormat,
    target: &SqlTarget,
    ddl: Result<&str, &str>,
    mut columns: Vec<String>,
    mut rows: tokio::sync::mpsc::Receiver<RowMessage>,
    progress: &ExportProgress,
) -> Result<Option<(usize, PathBuf)>> {
    let shown = resolve_path(path)?;
    // Replace what a link points to, not the link.
    let path = std::fs::canonicalize(&shown).unwrap_or_else(|_| shown.clone());
    let dir = path.parent().context("the export path has no folder")?;
    std::fs::create_dir_all(dir)
        .with_context(|| format!("failed to create parent directories for {path:?}"))?;
    let existing = std::fs::metadata(&path).ok();
    if existing.as_ref().is_some_and(|m| !m.is_file()) {
        bail!("{} is not a regular file", path.display());
    }
    let mut builder = tempfile::Builder::new();
    builder.prefix(".dbx-export-");
    // Without this only the owner could read the result.
    #[cfg(unix)]
    builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o666));
    let file = builder
        .tempfile_in(dir)
        .with_context(|| format!("failed to write to {}", dir.display()))?;

    let mut out = None;
    loop {
        let message = rows.blocking_recv();
        if let Some(RowMessage::Columns(names)) = message {
            columns = names;
            continue;
        }
        if out.is_none() {
            let buffer = BufWriter::new(CancellableWriter { inner: file.as_file(), progress });
            let columns = std::mem::take(&mut columns);
            out = Some(RowWriter::begin(buffer, format, target, ddl, columns, dir)?);
        }
        let writer = out.as_mut().expect("just set");
        match message {
            Some(RowMessage::Rows(records)) => {
                writer
                    .rows(&records)
                    .with_context(|| format!("failed to write {}", path.display()))?;
                progress.rows.store(writer.count, Ordering::Relaxed);
            }
            Some(RowMessage::Done) => break,
            _ => return Ok(None),
        }
    }
    let rows = out
        .expect("set before the loop ends")
        .finish()
        .with_context(|| format!("failed to write {}", path.display()))?;
    if progress.cancelled.load(Ordering::Relaxed) {
        return Ok(None);
    }
    if let Some(existing) = existing {
        std::fs::set_permissions(file.path(), existing.permissions())?;
    }
    file.persist(&path)
        .with_context(|| format!("failed to write {}", path.display()))?;
    Ok(Some((rows, shown)))
}

/// Writes one export piece by piece.
struct RowWriter<'a, W: Write + Seek + Send> {
    out: W,
    format: ExportFormat,
    target: &'a SqlTarget<'a>,
    columns: Vec<String>,
    count: usize,
    /// SQL that belongs after the last row.
    after_data: String,
    /// For xlsx, which only reaches `out` at the end; until then its rows are
    /// in a temporary file.
    workbook: Option<Workbook>,
}

impl<'a, W: Write + Seek + Send> RowWriter<'a, W> {
    /// Write what comes before the rows.
    ///
    /// A SQL dump starts with the table's DDL. `Err` says why there is none:
    /// it comes with a `DROP TABLE`, which must not go with partial data.
    fn begin(
        mut out: W,
        format: ExportFormat,
        target: &'a SqlTarget<'a>,
        ddl: Result<&str, &str>,
        columns: Vec<String>,
        temp_dir: &Path,
    ) -> Result<Self> {
        let mut after_data = String::new();
        let mut workbook = None;
        match format {
            ExportFormat::Csv => {
                let header: Vec<_> = columns.iter().map(|c| escape_csv_field(c)).collect();
                writeln!(out, "{}", header.join(","))?;
            }
            ExportFormat::Json => write!(out, "[")?,
            ExportFormat::SqlInsert => write!(out, "{}", target.header())?,
            ExportFormat::SqlDump => {
                write!(out, "{}", target.header())?;
                match ddl.map(str::trim_end) {
                    Ok(ddl) => {
                        let (before, after) = target.sequences(ddl);
                        after_data = after;
                        let end = if ddl.ends_with(';') { "" } else { ";" };
                        write!(
                            out,
                            "-- Structure\nDROP TABLE IF EXISTS {};\n{before}{ddl}{end}\n\n-- Data\n",
                            target.quoted()
                        )?;
                    }
                    Err(reason) => {
                        let reason = reason.replace(['\n', '\r'], " ");
                        write!(out, "-- No structure ({reason}): INSERTs only\n\n")?;
                    }
                }
            }
            ExportFormat::Xlsx => {
                let mut book = Workbook::new();
                // Next to the target: `/tmp` can itself be in memory.
                book.set_tempdir(temp_dir)?;
                let sheet = book.add_worksheet_with_constant_memory().set_name("Data")?;
                for (i, name) in columns.iter().enumerate() {
                    sheet.write_string(0, u16::try_from(i)?, name)?;
                }
                workbook = Some(book);
            }
        }
        Ok(Self { out, format, target, columns, count: 0, after_data, workbook })
    }

    fn rows(&mut self, records: &[Record]) -> Result<()> {
        match self.format {
            ExportFormat::Csv => {
                for record in records {
                    let fields: Vec<_> = record.values.iter().map(csv_field).collect();
                    writeln!(self.out, "{}", fields.join(","))?;
                }
            }
            ExportFormat::Json => {
                for (i, record) in records.iter().enumerate() {
                    let mut map = Map::new();
                    for (i, col) in self.columns.iter().enumerate() {
                        let val = record.values.get(i).unwrap_or(&Value::Null);
                        map.insert(col.clone(), value_to_json(val));
                    }
                    let object = serde_json::to_string_pretty(&JsonValue::Object(map))
                        .context("failed to serialize export dataset to JSON")?;
                    let comma = if self.count + i > 0 { "," } else { "" };
                    // One level deeper, inside the array. Line breaks in the
                    // data are escaped, so these are all layout.
                    write!(self.out, "{comma}\n  {}", object.replace('\n', "\n  "))?;
                }
            }
            ExportFormat::SqlInsert | ExportFormat::SqlDump => {
                write!(self.out, "{}", self.target.inserts(&self.columns, records))?;
            }
            ExportFormat::Xlsx => {
                if self.count + records.len() > MAX_XLSX_ROWS {
                    bail!("an Excel sheet holds at most {MAX_XLSX_ROWS} rows, use CSV instead");
                }
                let book = self.workbook.as_mut().context("no workbook")?;
                let sheet = book.worksheet_from_index(0)?;
                for (i, record) in records.iter().enumerate() {
                    write_xlsx_row(sheet, (self.count + i + 1) as u32, record)?;
                }
            }
        }
        self.count += records.len();
        Ok(())
    }

    /// Write what comes after the rows; returns how many there were.
    fn finish(mut self) -> Result<usize> {
        match self.format {
            ExportFormat::Csv => {}
            ExportFormat::Json if self.count == 0 => write!(self.out, "]")?,
            ExportFormat::Json => write!(self.out, "\n]")?,
            ExportFormat::SqlInsert | ExportFormat::SqlDump => {
                if self.count == 0 {
                    writeln!(self.out, "-- No records to export")?;
                }
                write!(self.out, "{}", self.after_data)?;
            }
            ExportFormat::Xlsx => self
                .workbook
                .as_mut()
                .context("no workbook")?
                .save_to_writer(&mut self.out)
                .context("failed to build the xlsx workbook")?,
        }
        self.out.flush()?;
        Ok(self.count)
    }
}

/// Excel's limit, less the header.
const MAX_XLSX_ROWS: usize = 1_048_575;

/// Numbers and booleans become real Excel cells; everything else is text.
fn write_xlsx_row(sheet: &mut Worksheet, row: u32, record: &Record) -> Result<()> {
    for (c, val) in record.values.iter().enumerate() {
        let col = u16::try_from(c)?;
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
                sheet.write_string(row, col, other.display_str())?;
            }
        }
    }
    Ok(())
}

/// NULL is an empty field, an empty string a quoted one, so importing the
/// file gives both back.
fn csv_field(val: &Value) -> String {
    match val {
        Value::Null => String::new(),
        Value::String(text) if text.is_empty() => "\"\"".to_string(),
        _ => escape_csv_field(&val.display_str()),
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

    fn bytes(
        format: ExportFormat,
        target: &SqlTarget,
        ddl: Result<&str, &str>,
        columns: &[String],
        records: &[Record],
    ) -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        let mut writer =
            RowWriter::begin(&mut out, format, target, ddl, columns.to_vec(), &std::env::temp_dir())
                .unwrap();
        // One at a time, as if every row were its own batch.
        for record in records {
            writer.rows(std::slice::from_ref(record)).unwrap();
        }
        assert_eq!(writer.finish().unwrap(), records.len());
        out.into_inner()
    }

    fn csv(columns: &[String], records: &[Record]) -> String {
        let out = bytes(ExportFormat::Csv, &target("MySQL", "t"), Err(""), columns, records);
        String::from_utf8(out).unwrap()
    }

    fn sql_insert(target: &SqlTarget, columns: &[String], records: &[Record]) -> String {
        let out = bytes(ExportFormat::SqlInsert, target, Err(""), columns, records);
        String::from_utf8(out).unwrap()
    }

    fn sql_dump(
        target: &SqlTarget,
        ddl: Result<&str, &str>,
        columns: &[String],
        records: &[Record],
    ) -> String {
        String::from_utf8(bytes(ExportFormat::SqlDump, target, ddl, columns, records)).unwrap()
    }

    #[test]
    fn test_json_export_is_one_array_whatever_the_batches() {
        let cols = ["a".to_string()];
        let row = |v: Value| Record { values: vec![v] };
        for recs in [vec![], vec![row(Value::Null)], vec![row(Value::Int(1)), row(Value::String("x\ny".into()))]] {
            let out = bytes(ExportFormat::Json, &target("MySQL", "t"), Err(""), &cols, &recs);
            let want: Vec<JsonValue> = recs
                .iter()
                .map(|r| serde_json::json!({ "a": value_to_json(&r.values[0]) }))
                .collect();
            assert_eq!(String::from_utf8(out).unwrap(), serde_json::to_string_pretty(&want).unwrap());
        }
    }

    #[tokio::test]
    async fn test_unfinished_export_keeps_the_old_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.csv");
        std::fs::write(&path, "old").unwrap();
        for finish in [false, true] {
            let (mut sink, rows) = RowSink::channel();
            let name = path.to_str().unwrap().to_string();
            let writer = tokio::task::spawn_blocking(move || {
                write_file(&name, ExportFormat::Csv, &target("MySQL", "t"), Err(""), vec![], rows, &Default::default())
            });
            sink.columns(vec!["a".to_string()]).await.unwrap();
            sink.row(Record { values: vec![Value::Int(1)] }).await.unwrap();
            if finish {
                sink.finish().await.unwrap();
            } else {
                drop(sink);
            }
            assert_eq!(writer.await.unwrap().unwrap().is_some(), finish);
            let want = if finish { "a\n1\n" } else { "old" };
            assert_eq!(std::fs::read_to_string(&path).unwrap(), want);
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }

    #[tokio::test]
    async fn test_cancelled_export_keeps_the_old_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.xlsx");
        std::fs::write(&path, "old").unwrap();
        let progress = Arc::new(ExportProgress::default());
        let (mut sink, rows) = RowSink::channel();
        let (name, shared) = (path.to_str().unwrap().to_string(), progress.clone());
        let writer = tokio::task::spawn_blocking(move || {
            write_file(&name, ExportFormat::Xlsx, &target("MySQL", "t"), Err(""), vec![], rows, &shared)
        });
        sink.columns(vec!["a".to_string()]).await.unwrap();
        sink.row(Record { values: vec![Value::Int(1)] }).await.unwrap();
        // Every row has arrived; only the file remains to be finished.
        progress.cancelled.store(true, Ordering::Relaxed);
        sink.finish().await.unwrap();
        assert!(writer.await.unwrap().is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    fn some(text: &str) -> Option<String> {
        Some(text.to_string())
    }

    #[test]
    fn test_csv_round_trip_keeps_null_and_empty_string_apart() {
        let cols = ["a", "b"].map(String::from);
        let recs = [Record { values: vec![Value::Null, Value::String(String::new())] }];
        let rows = parse_csv(&csv(&cols, &recs));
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

        let csv = csv(&cols, &recs);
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
            let sql = sql_insert(&target(driver, "t"), &cols, &recs);
            assert_eq!(sql.lines().last(), Some(want), "{driver}");
        }
    }

    #[test]
    fn test_postgres_dump_recreates_serial_sequences() {
        let ddl = "CREATE TABLE \"shop\".\"t\" (\n    \"id\" INT4 NOT NULL DEFAULT nextval('t_id_seq'::regclass)\n);";
        let recs = [Record { values: vec![Value::Int(7)] }];
        let dump = sql_dump(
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
        let dump = sql_dump(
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

        let sql = sql_insert(&target("MySQL", "users"), &cols, &recs);
        assert!(sql.contains("INSERT INTO `users` (`id`, `username`, `is_admin`) VALUES (100, 'O''Connor', TRUE);"));
    }

    #[test]
    fn test_sql_dump_includes_ddl_and_inserts() {
        let cols = vec!["id".to_string()];
        let recs = vec![Record { values: vec![Value::Int(1)] }];
        let dump = sql_dump(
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
        let dump = sql_dump(&target("MySQL", "users"), Ok("CREATE TABLE t (id int);"), &cols, &recs);
        assert!(dump.contains("CREATE TABLE t (id int);\n"));
        assert!(!dump.contains(";;"));
    }

    #[test]
    fn test_sql_dump_without_ddl_falls_back_to_inserts() {
        let cols = vec!["id".to_string()];
        let recs = vec![Record { values: vec![Value::Int(1)] }];
        let dump = sql_dump(&target("MySQL", "query_result"), Err("a query result"), &cols, &recs);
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
        let bytes = bytes(ExportFormat::Xlsx, &target("MySQL", "t"), Err(""), &cols, &recs);
        assert!(bytes.len() > 4);
        assert_eq!(&bytes[..2], b"PK");
    }
}
