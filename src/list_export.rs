//! Structured file-list exports. A single column model feeds the table, CSV, XML and HTML.
//! Keep the original file-name, extension, size and local-time semantics.
use crate::parity::{dotnet_extension, dotnet_stem};
use std::time::SystemTime;

/// Values used from the original TNXFileItem: name (+4, the name without extension for files, whole for folders), extension (+8, no dot), size (+0x20),
/// time (+0x28), attributes, description (+0x10).
#[derive(Clone, Debug, Default)]
pub struct ExportRow {
    pub name: String,
    pub extension: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub attributes: u32,
    pub description: String,
}

impl ExportRow {
    /// Splits a list name like the list's name and extension columns (folders are not split).
    pub fn new(
        file_name: &str,
        is_dir: bool,
        size: u64,
        modified: Option<SystemTime>,
        attributes: u32,
        description: String,
    ) -> Self {
        let (name, extension) = if is_dir {
            (file_name.to_owned(), String::new())
        } else {
            (
                dotnet_stem(file_name).to_owned(),
                dotnet_extension(file_name)
                    .trim_start_matches('.')
                    .to_owned(),
            )
        };
        Self {
            name,
            extension,
            is_dir,
            size,
            modified,
            attributes,
            description,
        }
    }
    /// Original TNXFileItem.GetFileName (0x7d25dc): folders keep the name, others "%s.%s" when there is an extension.
    pub fn file_name(&self) -> String {
        if self.is_dir || self.extension.is_empty() {
            self.name.clone()
        } else {
            format!("{}.{}", self.name, self.extension)
        }
    }
}

/// Columns to save (gbColumns). chkFileName is always on and not stored. Defaults as in the DFM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Columns {
    pub extension: bool,
    pub size: bool,
    pub size_comma: bool,
    pub date: bool,
    pub time: bool,
    pub attributes: bool,
    pub description: bool,
}

impl Default for Columns {
    fn default() -> Self {
        Self {
            extension: true,
            size: true,
            size_comma: false,
            date: true,
            time: true,
            attributes: false,
            description: false,
        }
    }
}

/// FloatToStrF(size, ffNumber, 15, 0): thousands separators.
fn grouped(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// (year, month, day, hour, minute, second) of the time. Without a time, FILETIME 0 = 1601-01-01 00:00:00.
/// Fixed: the original converted the UTC FILETIME (+0x28) directly with FileTimeToSystemTime and wrote UTC date and time
/// that differed from the list display (DateToStr, local time). Here local time is used like the list.
fn parts(time: Option<SystemTime>) -> (i32, u32, u32, u32, u32, u32) {
    use chrono::{Datelike, Timelike};
    match time {
        Some(time) => {
            let local = chrono::DateTime::<chrono::Local>::from(time);
            (
                local.year(),
                local.month(),
                local.day(),
                local.hour(),
                local.minute(),
                local.second(),
            )
        }
        None => (1601, 1, 1, 0, 0, 0),
    }
}

/// File formats available in the export dialog.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Format {
    #[default]
    Csv,
    Xml,
    Html,
}

impl Format {
    pub const ALL: [Self; 3] = [Self::Csv, Self::Xml, Self::Html];
    pub fn label(self) -> &'static str {
        match self {
            Self::Csv => "CSV",
            Self::Xml => "XML",
            Self::Html => "HTML",
        }
    }
    pub fn extension(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Xml => "xml",
            Self::Html => "html",
        }
    }
    pub fn pattern(self) -> &'static str {
        match self {
            Self::Csv => "*.csv",
            Self::Xml => "*.xml",
            Self::Html => "*.html",
        }
    }
    pub fn from_setting(value: &str) -> Self {
        match value {
            "xml" => Self::Xml,
            "html" => Self::Html,
            _ => Self::Csv,
        }
    }
}

/// A stable identifier independent of the active UI language or column index.
/// Extension remains a flag on the name column, matching the original export.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Field {
    Name,
    Size,
    Date,
    Time,
    Attributes,
    Description,
}
impl Field {
    pub const ALL: [Self; 6] = [
        Self::Name,
        Self::Size,
        Self::Date,
        Self::Time,
        Self::Attributes,
        Self::Description,
    ];
    pub fn key(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Size => "size",
            Self::Date => "date",
            Self::Time => "time",
            Self::Attributes => "attributes",
            Self::Description => "description",
        }
    }
    pub fn caption_key(self) -> &'static str {
        match self {
            Self::Name => "Caption.chkFileName",
            Self::Size => "Caption.chkFileSize",
            Self::Date => "Caption.chkDate",
            Self::Time => "Caption.chkTime",
            Self::Attributes => "Caption.chkAttributes",
            Self::Description => "Caption.chkDescription",
        }
    }
    pub fn english(self) -> &'static str {
        match self {
            Self::Name => "Filename",
            Self::Size => "Size",
            Self::Date => "Date",
            Self::Time => "Time",
            Self::Attributes => "Attributes",
            Self::Description => "Description",
        }
    }
    pub fn enabled(self, columns: &Columns) -> bool {
        match self {
            Self::Name => true,
            Self::Size => columns.size,
            Self::Date => columns.date,
            Self::Time => columns.time,
            Self::Attributes => columns.attributes,
            Self::Description => columns.description,
        }
    }
    pub fn value(self, row: &ExportRow, columns: &Columns) -> String {
        match self {
            Self::Name => {
                if columns.extension {
                    row.file_name()
                } else {
                    row.name.clone()
                }
            }
            Self::Size => {
                if columns.size_comma {
                    grouped(row.size)
                } else {
                    row.size.to_string()
                }
            }
            Self::Date => {
                let (y, m, d, _, _, _) = parts(row.modified);
                format!("{y:04}/{m:02}/{d:02}")
            }
            Self::Time => {
                let (_, _, _, h, m, s) = parts(row.modified);
                format!("{h:02}:{m:02}:{s:02}")
            }
            Self::Attributes => crate::listing::attr_string(row.attributes),
            Self::Description => row.description.clone(),
        }
    }
}

impl Columns {
    pub fn fields(&self) -> Vec<Field> {
        Field::ALL
            .into_iter()
            .filter(|field| field.enabled(self))
            .collect()
    }
}

use std::io::{self, Write};

/// RFC 4180 quoting. Keep the original text including delimiters, line
/// breaks and Unicode. CSV is UTF-8 with a BOM for Windows spreadsheet apps.
fn csv_cell(out: &mut impl Write, text: &str) -> io::Result<()> {
    if !text.contains([',', '"', '\r', '\n']) {
        return out.write_all(text.as_bytes());
    }
    out.write_all(b"\"")?;
    for (i, part) in text.split('"').enumerate() {
        if i != 0 {
            out.write_all(b"\"\"")?;
        }
        out.write_all(part.as_bytes())?;
    }
    out.write_all(b"\"")
}

/// XML 1.0 character rules and markup escaping, shared with HTML. Numeric
/// references preserve carriage returns that XML would otherwise normalize.
fn markup(out: &mut impl Write, text: &str) -> io::Result<()> {
    let mut start = 0;
    for (at, c) in text.char_indices() {
        let replacement = match c {
            '&' => "&amp;",
            '<' => "&lt;",
            '>' => "&gt;",
            '"' => "&quot;",
            '\'' => "&apos;",
            '\r' => "&#13;",
            c if !matches!(c, '\t' | '\n' | '\u{20}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..='\u{10ffff}') => {
                "\u{fffd}"
            }
            _ => continue,
        };
        out.write_all(&text.as_bytes()[start..at])?;
        out.write_all(replacement.as_bytes())?;
        start = at + c.len_utf8();
    }
    out.write_all(&text.as_bytes()[start..])
}

/// Serialize in preview order, using exactly the visible fields and cell
/// values. No intermediate joined text or full document allocation.
pub fn write_table(
    out: &mut impl Write,
    format: Format,
    title: &str,
    fields: &[Field],
    headers: &[String],
    order: impl IntoIterator<Item = usize>,
    mut value: impl FnMut(usize, Field) -> String,
) -> io::Result<()> {
    if fields.is_empty() || headers.len() != fields.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid export columns",
        ));
    }
    match format {
        Format::Csv => {
            out.write_all(b"\xef\xbb\xbf")?;
            for (i, header) in headers.iter().enumerate() {
                if i != 0 {
                    out.write_all(b",")?;
                }
                csv_cell(out, header)?;
            }
            out.write_all(b"\r\n")?;
        }
        Format::Xml => {
            out.write_all(
                b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<file-list>\n  <columns>\n",
            )?;
            for (field, header) in fields.iter().zip(headers) {
                write!(out, "    <column key=\"{}\">", field.key())?;
                markup(out, header)?;
                out.write_all(b"</column>\n")?;
            }
            out.write_all(b"  </columns>\n  <rows>\n")?;
        }
        Format::Html => {
            out.write_all(b"<!doctype html>\n<html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>")?;
            markup(out, title)?;
            out.write_all(b"</title><style>body{font:14px system-ui,sans-serif;margin:24px;color:#20242a;background:#fff}table{border-collapse:collapse;min-width:60%;max-width:100%}caption{text-align:left;font-weight:600;font-size:18px;margin-bottom:12px}th,td{border:1px solid #d5dae1;padding:7px 12px;text-align:left;white-space:pre-wrap;overflow-wrap:anywhere}th{background:#e9eef5;position:sticky;top:0}tbody tr:nth-child(even){background:#f6f8fb}.size{text-align:right;font-variant-numeric:tabular-nums}</style></head><body><table><caption>")?;
            markup(out, title)?;
            out.write_all(b"</caption><thead><tr>")?;
            for (field, header) in fields.iter().zip(headers) {
                write!(out, "<th scope=\"col\" class=\"{}\">", field.key())?;
                markup(out, header)?;
                out.write_all(b"</th>")?;
            }
            out.write_all(b"</tr></thead><tbody>\n")?;
        }
    }
    for row in order {
        match format {
            Format::Csv => {}
            Format::Xml => out.write_all(b"    <item>")?,
            Format::Html => out.write_all(b"<tr>")?,
        }
        for (i, &field) in fields.iter().enumerate() {
            let text = value(row, field);
            match format {
                Format::Csv => {
                    if i != 0 {
                        out.write_all(b",")?;
                    }
                    csv_cell(out, &text)?;
                }
                Format::Xml => {
                    write!(out, "<{}>", field.key())?;
                    markup(out, &text)?;
                    write!(out, "</{}>", field.key())?;
                }
                Format::Html => {
                    write!(out, "<td class=\"{}\">", field.key())?;
                    markup(out, &text)?;
                    out.write_all(b"</td>")?;
                }
            }
        }
        out.write_all(match format {
            Format::Csv => b"\r\n",
            Format::Xml => b"</item>\n",
            Format::Html => b"</tr>\n",
        })?;
    }
    match format {
        Format::Csv => Ok(()),
        Format::Xml => out.write_all(b"  </rows>\n</file-list>\n"),
        Format::Html => out.write_all(b"</tbody></table></body></html>\n"),
    }
}

/// Transactional, bounded-memory save. A failed write cannot truncate an
/// existing report. The caller runs this on a worker rather than the UI thread.
pub fn save_table(
    path: &std::path::Path,
    format: Format,
    title: &str,
    fields: &[Field],
    headers: &[String],
    order: impl IntoIterator<Item = usize>,
    value: impl FnMut(usize, Field) -> String,
) -> Result<(), String> {
    crate::settings::atomic_write_with(path, |file| {
        let mut out = io::BufWriter::with_capacity(64 * 1024, file);
        write_table(&mut out, format, title, fields, headers, order, value)?;
        out.flush()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structured_export_preserves_names_columns_and_escapes_data() {
        let rows = [
            ExportRow::new(
                "report.final.TXT",
                false,
                1_234_567,
                None,
                0x21,
                "say, \"hi\"\r\n<&>\u{1}".into(),
            ),
            ExportRow::new("photos.2024", true, 0, None, 0x10, String::new()),
        ];
        let columns = Columns {
            size_comma: true,
            attributes: true,
            description: true,
            ..Default::default()
        };
        let fields = columns.fields();
        let headers = fields
            .iter()
            .map(|f| f.english().to_owned())
            .collect::<Vec<_>>();
        let render = |format| {
            let mut out = Vec::new();
            write_table(
                &mut out,
                format,
                "<List & files>",
                &fields,
                &headers,
                [1, 0],
                |i, f| f.value(&rows[i], &columns),
            )
            .unwrap();
            String::from_utf8(out).unwrap()
        };
        let csv = render(Format::Csv);
        assert!(csv.starts_with("\u{feff}Filename,Size,Date,Time,Attributes,Description\r\nphotos.2024,0,1601/01/01,00:00:00,"));
        assert!(csv.contains("report.final.TXT,\"1,234,567\",1601/01/01,00:00:00,A_R_,\"say, \"\"hi\"\"\r\n<&>\u{1}\""));
        let xml = render(Format::Xml);
        assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"));
        assert!(
            xml.find("<name>photos.2024").unwrap() < xml.find("<name>report.final.TXT").unwrap()
        );
        assert!(xml.contains(
            "<description>say, &quot;hi&quot;&#13;\n&lt;&amp;&gt;\u{fffd}</description>"
        ));
        assert!(!xml.contains('\u{1}'));
        let html = render(Format::Html);
        assert!(html.contains("<caption>&lt;List &amp; files&gt;</caption>"));
        assert!(html.contains("<td class=\"size\">1,234,567</td>"));
        assert!(html.contains("say, &quot;hi&quot;&#13;\n&lt;&amp;&gt;"));
        assert!(!html.contains("<&>"));
        assert_eq!(
            Field::Name.value(
                &rows[0],
                &Columns {
                    extension: false,
                    ..columns
                }
            ),
            "report.final"
        );
        assert_eq!(
            Field::Name.value(
                &rows[1],
                &Columns {
                    extension: false,
                    ..columns
                }
            ),
            "photos.2024"
        );
    }

    #[test]
    fn save_failure_preserves_existing_file_and_cleans_staging() {
        let dir = std::env::temp_dir().join(format!(
            "ndr-export-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("report.csv");
        std::fs::write(&path, b"old").unwrap();
        assert!(save_table(&path, Format::Csv, "", &[], &[], [], |_, _| unreachable!()).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        save_table(
            &path,
            Format::Csv,
            "",
            &[Field::Name],
            &["Name".into()],
            0..2,
            |row, _| format!("file{row}"),
        )
        .unwrap();
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"\xef\xbb\xbfName\r\nfile0\r\nfile1\r\n"
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn large_export_is_streamed_in_bounded_writes() {
        #[derive(Default)]
        struct Count {
            bytes: usize,
            max: usize,
            rows: usize,
        }
        impl Write for Count {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.bytes += bytes.len();
                self.max = self.max.max(bytes.len());
                self.rows += bytes.iter().filter(|&&b| b == b'\n').count();
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut out = Count::default();
        write_table(
            &mut out,
            Format::Csv,
            "",
            &[Field::Name, Field::Size],
            &["Name".into(), "Size".into()],
            0..100_000,
            |i, f| {
                if f == Field::Name {
                    format!("file-{i:06}.txt")
                } else {
                    i.to_string()
                }
            },
        )
        .unwrap();
        assert_eq!(out.rows, 100_001);
        assert!(out.bytes > 2_000_000 && out.max < 64);
    }
}
