use std::collections::BTreeMap;
use std::io::{Cursor, Read};

use async_trait::async_trait;
use calamine::{Data, DataType, Ods, Reader as _, Xls, Xlsx};
use quick_xml::events::{BytesStart, Event};
use rago_core::RagoError;
use serde_json::Value;

use crate::chunker::Document;
use crate::loader::{DocumentLoader, RawDocument};

/// Limit on unpacked data, so that a small file cannot expand until memory runs out.
const MAX_UNPACKED_BYTES: u64 = 128 * 1024 * 1024;

fn unreadable(what: &str, reason: impl std::fmt::Display) -> RagoError {
    RagoError::InvalidSpec(format!("cannot read {what} document: {reason}"))
}

/// Runs a parser off the async runtime and wraps its text into a `Document`.
async fn load_with(
    raw: &RawDocument,
    format: &'static str,
    parse: fn(&[u8]) -> Result<String, RagoError>,
) -> Result<Document, RagoError> {
    let bytes = raw.bytes.clone();
    let content = tokio::task::spawn_blocking(move || parse(&bytes))
        .await
        .map_err(|_| unreadable(format, "the parser stopped unexpectedly"))??;
    let mut doc = Document::new(&raw.id, &raw.filename, content);
    doc.metadata = raw.metadata.clone();
    doc.metadata
        .entry("source_format".to_string())
        .or_insert_with(|| Value::String(format.to_string()));
    Ok(doc)
}

/// Word loader (`.docx`, #155). Headings, lists and tables become Markdown; images, comments,
/// headers and footers are left out.
#[derive(Debug, Default, Clone, Copy)]
pub struct DocxLoader;

#[async_trait]
impl DocumentLoader for DocxLoader {
    fn supported_extensions(&self) -> &[&str] {
        &["docx"]
    }

    async fn load(&self, raw: &RawDocument) -> Result<Document, RagoError> {
        load_with(raw, "docx", docx_to_markdown).await
    }
}

/// Spreadsheet loader (`.xlsx`, `.xlsm`, `.xls`, `.ods`, #155). Every sheet becomes a heading with a
/// Markdown table of the stored values; formulas are not recalculated.
#[derive(Debug, Default, Clone, Copy)]
pub struct SpreadsheetLoader;

#[async_trait]
impl DocumentLoader for SpreadsheetLoader {
    fn supported_extensions(&self) -> &[&str] {
        &["xlsx", "xlsm", "xls", "ods"]
    }

    async fn load(&self, raw: &RawDocument) -> Result<Document, RagoError> {
        load_with(raw, "spreadsheet", spreadsheet_to_markdown).await
    }
}

fn spreadsheet_to_markdown(bytes: &[u8]) -> Result<String, RagoError> {
    let failed = |e: &dyn std::fmt::Display| unreadable("spreadsheet", e);
    if !bytes.starts_with(b"PK") {
        return sheets_to_markdown(Xls::new(Cursor::new(bytes)).map_err(|e| failed(&e))?);
    }
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| failed(&e))?;
    let mut left = MAX_UNPACKED_BYTES;
    for idx in 0..archive.len() {
        let entry = archive.by_index(idx).map_err(|e| failed(&e))?;
        let size = std::io::copy(&mut entry.take(left + 1), &mut std::io::sink())
            .map_err(|e| failed(&e))?;
        left = left
            .checked_sub(size)
            .ok_or_else(|| failed(&"too large when unpacked"))?;
    }
    // Opened by format instead of trying each one, which would hide why a file cannot be read.
    if archive.index_for_name("content.xml").is_some() {
        sheets_to_markdown(Ods::new(Cursor::new(bytes)).map_err(|e| failed(&e))?)
    } else {
        sheets_to_markdown(Xlsx::new(Cursor::new(bytes)).map_err(|e| failed(&e))?)
    }
}

fn sheets_to_markdown<'a, R>(mut workbook: R) -> Result<String, RagoError>
where
    R: calamine::Reader<Cursor<&'a [u8]>>,
    R::Error: std::fmt::Display,
{
    let mut out = String::new();
    for name in workbook.sheet_names() {
        let range = workbook
            .worksheet_range(&name)
            .map_err(|e| unreadable("spreadsheet", e))?;
        let rows: Vec<Vec<String>> = range
            .rows()
            .map(|row| row.iter().map(cell_text).collect())
            .filter(|row: &Vec<String>| row.iter().any(|cell| !cell.is_empty()))
            .collect();
        if rows.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&format!("# {name}\n\n"));
        push_table(&mut out, &rows);
    }
    Ok(out)
}

fn cell_text(cell: &Data) -> String {
    if let Data::DateTime(value) = cell
        && value.is_datetime()
        && let Some(time) = cell.as_datetime()
    {
        let format = if time.time() == chrono::NaiveTime::MIN {
            "%Y-%m-%d"
        } else {
            "%Y-%m-%d %H:%M:%S"
        };
        return time.format(format).to_string();
    }
    cell.to_string()
}

fn push_table(out: &mut String, rows: &[Vec<String>]) {
    let width = rows.iter().map(Vec::len).max().unwrap_or(0);
    for (idx, row) in rows.iter().enumerate() {
        out.push('|');
        for col in 0..width {
            let cell = row.get(col).map(String::as_str).unwrap_or_default();
            let cell = cell.split_whitespace().collect::<Vec<_>>().join(" ");
            out.push_str(&format!(" {} |", cell.replace('|', "\\|")));
        }
        out.push('\n');
        if idx == 0 {
            out.push('|');
            out.push_str(&" --- |".repeat(width));
            out.push('\n');
        }
    }
}

fn docx_to_markdown(bytes: &[u8]) -> Result<String, RagoError> {
    let failed = |e: &dyn std::fmt::Display| unreadable("docx", e);
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| failed(&e))?;
    let mut read = |name: &str| -> Result<Option<String>, RagoError> {
        let entry = match archive.by_name(name) {
            Ok(entry) => entry,
            Err(zip::result::ZipError::FileNotFound) => return Ok(None),
            Err(e) => return Err(failed(&e)),
        };
        let mut text = String::new();
        let size = entry
            .take(MAX_UNPACKED_BYTES + 1)
            .read_to_string(&mut text)
            .map_err(|e| failed(&e))?;
        if size as u64 > MAX_UNPACKED_BYTES {
            return Err(failed(&"too large when unpacked"));
        }
        Ok(Some(text))
    };
    let headings = match read("word/styles.xml")? {
        Some(styles) => heading_styles(&styles)?,
        None => BTreeMap::new(),
    };
    let body = read("word/document.xml")?.ok_or_else(|| failed(&"it has no word/document.xml"))?;
    docx_body_to_markdown(&body, &headings)
}

/// Maps style ids to heading levels. Ids are localised (Vietnamese Word writes `u1`), while built-in
/// names always are `heading 1` to `heading 9`.
fn heading_styles(xml: &str) -> Result<BTreeMap<String, usize>, RagoError> {
    let mut reader = quick_xml::Reader::from_str(xml);
    let mut levels = BTreeMap::new();
    let mut style_id = String::new();
    loop {
        match reader.read_event().map_err(|e| unreadable("docx", e))? {
            Event::Eof => return Ok(levels),
            Event::Start(e) | Event::Empty(e) => match local_name(&e).as_str() {
                "style" => style_id = attribute(&e, "styleId").unwrap_or_default(),
                "name" => {
                    let level = attribute(&e, "val").and_then(|name| {
                        let name = name.to_lowercase();
                        match name.as_str() {
                            "title" => Some(1),
                            _ => name.strip_prefix("heading ")?.trim().parse().ok(),
                        }
                    });
                    if let Some(level) = level {
                        levels.insert(style_id.clone(), level);
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
}

#[derive(Default)]
struct Paragraph {
    text: String,
    heading: Option<usize>,
    list_item: bool,
}

#[derive(Default)]
struct Table {
    rows: Vec<Vec<String>>,
}

fn docx_body_to_markdown(
    xml: &str,
    headings: &BTreeMap<String, usize>,
) -> Result<String, RagoError> {
    let mut reader = quick_xml::Reader::from_str(xml);
    let mut out = String::new();
    // A cell can hold another table, and a text box another paragraph.
    let mut tables: Vec<Table> = Vec::new();
    let mut paragraphs: Vec<Paragraph> = Vec::new();
    let mut in_text = false;
    loop {
        match reader.read_event().map_err(|e| unreadable("docx", e))? {
            Event::Eof => return Ok(out),
            Event::Start(e) => match local_name(&e).as_str() {
                // The same content again, for older programs.
                "Fallback" => {
                    reader
                        .read_to_end(e.name())
                        .map_err(|e| unreadable("docx", e))?;
                }
                "p" => paragraphs.push(Paragraph::default()),
                "tbl" => tables.push(Table::default()),
                "tr" => {
                    if let Some(table) = tables.last_mut() {
                        table.rows.push(Vec::new());
                    }
                }
                "tc" => {
                    if let Some(row) = tables.last_mut().and_then(|t| t.rows.last_mut()) {
                        row.push(String::new());
                    }
                }
                "t" => in_text = true,
                "numPr" => {
                    if let Some(paragraph) = paragraphs.last_mut() {
                        paragraph.list_item = true;
                    }
                }
                _ => {}
            },
            Event::Empty(e) => {
                let Some(paragraph) = paragraphs.last_mut() else {
                    continue;
                };
                match local_name(&e).as_str() {
                    "tab" => paragraph.text.push(' '),
                    "br" | "cr" => paragraph.text.push('\n'),
                    "noBreakHyphen" => paragraph.text.push('-'),
                    "pStyle" => {
                        paragraph.heading =
                            attribute(&e, "val").and_then(|id| headings.get(&id).copied());
                    }
                    _ => {}
                }
            }
            Event::Text(e) if in_text => {
                if let Some(paragraph) = paragraphs.last_mut() {
                    paragraph.text.push_str(&e.xml10_content());
                }
            }
            Event::GeneralRef(e) if in_text => {
                let resolved = match e.resolve_char_ref().map_err(|e| unreadable("docx", e))? {
                    Some(c) => c.to_string(),
                    None => quick_xml::escape::resolve_predefined_entity(&e)
                        .unwrap_or_default()
                        .to_string(),
                };
                if let Some(paragraph) = paragraphs.last_mut() {
                    paragraph.text.push_str(&resolved);
                }
            }
            Event::End(e) => match e.local_name().as_ref() {
                "t" => in_text = false,
                "p" => {
                    if let Some(paragraph) = paragraphs.pop() {
                        finish_paragraph(&paragraph, &mut paragraphs, &mut tables, &mut out);
                    }
                }
                "tbl" => {
                    if let Some(table) = tables.pop() {
                        finish_table(&table, &mut tables, &mut out);
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
}

fn finish_paragraph(
    paragraph: &Paragraph,
    outer: &mut [Paragraph],
    tables: &mut [Table],
    out: &mut String,
) {
    let text = paragraph.text.trim();
    if text.is_empty() {
        return;
    }
    if let Some(outer) = outer.last_mut() {
        outer.text.push_str(text);
        outer.text.push(' ');
    } else if let Some(cell) = current_cell(tables) {
        cell.push_str(text);
        cell.push(' ');
    } else if let Some(level) = paragraph.heading {
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        out.push_str(&format!("{} {text}\n\n", "#".repeat(level.clamp(1, 6))));
    } else if paragraph.list_item {
        out.push_str(&format!("- {text}\n"));
    } else {
        out.push_str(text);
        out.push_str("\n\n");
    }
}

fn finish_table(table: &Table, outer: &mut [Table], out: &mut String) {
    if let Some(cell) = current_cell(outer) {
        for row in &table.rows {
            cell.push_str(&row.iter().map(|c| c.trim()).collect::<Vec<_>>().join(", "));
            cell.push_str("; ");
        }
    } else if !table.rows.is_empty() {
        if !out.is_empty() && !out.ends_with("\n\n") {
            out.push('\n');
        }
        push_table(out, &table.rows);
        out.push('\n');
    }
}

fn current_cell(tables: &mut [Table]) -> Option<&mut String> {
    tables.last_mut()?.rows.last_mut()?.last_mut()
}

fn local_name(e: &BytesStart<'_>) -> String {
    e.local_name().as_ref().to_string()
}

fn attribute(e: &BytesStart<'_>, name: &str) -> Option<String> {
    e.attributes()
        .flatten()
        .find(|a| a.key.local_name().as_ref() == name)
        .and_then(|a| {
            a.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                .ok()
                .map(|v| v.into_owned())
        })
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;

    fn zipped(files: &[(&str, &str)]) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, content) in files {
            zip.start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(content.as_bytes()).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    #[tokio::test]
    async fn docx_keeps_headings_lists_and_tables() {
        let styles = r#"<w:styles xmlns:w="w"><w:style w:styleId="u1"><w:name w:val="heading 1"/></w:style></w:styles>"#;
        let document = r#"<w:document xmlns:w="w" xmlns:mc="mc"><w:body>
            <w:p><w:pPr><w:pStyle w:val="u1"/></w:pPr><w:r><w:t>Quy định</w:t></w:r><w:r><w:t xml:space="preserve"> chung</w:t></w:r></w:p>
            <w:p><w:r><w:t>Phí &lt; 5% &amp; miễn</w:t><w:tab/><w:t>thuế</w:t></w:r><w:r><w:delText>đã xoá</w:delText></w:r></w:p>
            <w:p><w:pPr><w:numPr><w:ilvl w:val="0"/></w:numPr></w:pPr><w:r><w:t>Mục một</w:t></w:r></w:p>
            <w:tbl><w:tr><w:tc><w:p><w:r><w:t>Tên</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Số | lượng</w:t></w:r></w:p></w:tc></w:tr>
            <w:tr><w:tc><w:p><w:r><w:t>Bút</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>12</w:t></w:r></w:p></w:tc></w:tr></w:tbl>
            <mc:AlternateContent><mc:Fallback><w:p><w:r><w:t>bản cũ</w:t></w:r></w:p></mc:Fallback></mc:AlternateContent>
            </w:body></w:document>"#;
        let raw = RawDocument {
            bytes: zipped(&[("word/styles.xml", styles), ("word/document.xml", document)]),
            ..RawDocument::from_text("d1", "quy-dinh.docx", "")
        };
        let doc = DocxLoader.load(&raw).await.unwrap();
        assert_eq!(
            doc.content,
            "# Quy định chung\n\nPhí < 5% & miễn thuế\n\n- Mục một\n\n| Tên | Số \\| lượng |\n| --- | --- |\n| Bút | 12 |\n\n"
        );
        assert_eq!(doc.metadata["source_format"], "docx");
    }

    #[tokio::test]
    async fn xlsx_sheets_become_tables() {
        let files = [
            (
                "[Content_Types].xml",
                r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"/>"#,
            ),
            (
                "_rels/.rels",
                r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#,
            ),
            (
                "xl/_rels/workbook.xml.rels",
                r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#,
            ),
            (
                "xl/workbook.xml",
                r#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Bảng giá" sheetId="1" r:id="rId1"/></sheets></workbook>"#,
            ),
            (
                "xl/styles.xml",
                r#"<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><cellXfs count="2"><xf numFmtId="0"/><xf numFmtId="14"/></cellXfs></styleSheet>"#,
            ),
            (
                "xl/worksheets/sheet1.xml",
                r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>
                <row r="1"><c r="A1" t="inlineStr"><is><t>Gói</t></is></c><c r="B1" t="inlineStr"><is><t>Giá</t></is></c><c r="C1" t="inlineStr"><is><t>Từ ngày</t></is></c></row>
                <row r="3"><c r="A3" t="inlineStr"><is><t>Cơ bản</t></is></c><c r="B3"><v>99000</v></c><c r="C3" s="1"><v>45658</v></c></row>
                </sheetData></worksheet>"#,
            ),
        ];
        let raw = RawDocument {
            bytes: zipped(&files),
            ..RawDocument::from_text("s1", "bang-gia.xlsx", "")
        };
        let doc = SpreadsheetLoader.load(&raw).await.unwrap();
        assert_eq!(
            doc.content,
            "# Bảng giá\n\n| Gói | Giá | Từ ngày |\n| --- | --- | --- |\n| Cơ bản | 99000 | 2025-01-01 |\n"
        );
    }

    #[tokio::test]
    async fn broken_files_are_reported_not_panicked_on() {
        for (name, bytes) in [
            ("a.docx", b"not a zip".to_vec()),
            ("a.docx", zipped(&[("other.xml", "<a/>")])),
            ("a.docx", zipped(&[("word/document.xml", "<w:p><w:t>")])),
            ("a.xlsx", b"PK\x03\x04garbage".to_vec()),
            ("a.xlsx", b"garbage".to_vec()),
        ] {
            let raw = RawDocument {
                bytes,
                ..RawDocument::from_text("x", name, "")
            };
            let res = crate::loader::LoaderRegistry::with_defaults()
                .load(&raw)
                .await;
            assert!(
                res.is_err() || res.unwrap().content.trim().is_empty(),
                "{name}"
            );
        }
    }
}
