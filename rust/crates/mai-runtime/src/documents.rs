//! Native structured document I/O. Office edits replace only the selected XML
//! member; unrelated ZIP members, relationships and embedded media are preserved.
use crate::workspace_tools::Workspace;
use roxmltree::{Document as Xml, Node};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{Read, Write},
    path::Path,
};
use zip::{write::SimpleFileOptions, ZipArchive, ZipWriter};
const W: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
const A: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";
const R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const S: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
type Archive = ZipArchive<File>;
fn archive(path: &Path) -> Result<Archive, String> {
    let z =
        ZipArchive::new(File::open(path).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    if z.len() > 10000 {
        return Err("Office archive has too many members".into());
    }
    if z.decompressed_size().ok_or("unknown Office archive size")? > 256 * 1024 * 1024 {
        return Err("Office archive exceeds 256 MiB uncompressed".into());
    }
    Ok(z)
}
fn xml(z: &mut Archive, name: &str) -> Result<String, String> {
    let mut f = z
        .by_name(name)
        .map_err(|e| format!("Office member {name}: {e}"))?;
    if f.size() > 16 * 1024 * 1024 {
        return Err("Office XML member exceeds 16 MiB".into());
    }
    let mut s = String::new();
    f.read_to_string(&mut s).map_err(|e| e.to_string())?;
    Ok(s)
}
fn parse(xml: &str) -> Result<Xml<'_>, String> {
    Xml::parse(xml).map_err(|e| format!("Office XML: {e}"))
}
fn tag(n: Node<'_, '_>, ns: &str, name: &str) -> bool {
    n.has_tag_name((ns, name))
}
fn text(n: Node<'_, '_>, ns: &str) -> String {
    n.descendants()
        .filter(|c| tag(*c, ns, "t") || tag(*c, ns, "tab") || tag(*c, ns, "br"))
        .map(|n| match n.tag_name().name() {
            "tab" => "\t",
            "br" => "\n",
            _ => n.text().unwrap_or(""),
        })
        .collect()
}
fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}
fn qualified(n: Node<'_, '_>, ns: &str, name: &str) -> String {
    match n.lookup_prefix(ns) {
        Some(p) => format!("{p}:{name}"),
        None => name.into(),
    }
}
fn body<'a>(doc: &'a Xml<'a>) -> Result<Node<'a, 'a>, String> {
    doc.descendants()
        .find(|n| tag(*n, W, "body"))
        .ok_or_else(|| "DOCX body missing".into())
}
fn nth<'a>(
    mut nodes: impl Iterator<Item = Node<'a, 'a>>,
    index: usize,
    label: &str,
) -> Result<Node<'a, 'a>, String> {
    if index == 0 {
        return Err(format!("{label} index must be 1-based"));
    }
    nodes
        .nth(index - 1)
        .ok_or_else(|| format!("{label} index {index} out of range"))
}
fn word_cell<'a>(
    table: Node<'a, 'a>,
    row_index: usize,
    column: usize,
) -> Result<Node<'a, 'a>, String> {
    let mut previous = BTreeMap::new();
    for (row_number, row) in table.children().filter(|n| tag(*n, W, "tr")).enumerate() {
        let number = |n: Option<Node<'a, 'a>>, default: usize| -> Result<usize, String> {
            n.and_then(|n| n.attribute((W, "val")))
                .map(|v| v.parse().map_err(|_| "invalid DOCX grid span".into()))
                .transpose()
                .map(|v| v.unwrap_or(default))
        };
        let mut offset = number(
            row.children()
                .find(|n| tag(*n, W, "trPr"))
                .and_then(|n| n.children().find(|n| tag(*n, W, "gridBefore"))),
            0,
        )?;
        let mut mapped = BTreeMap::new();
        let mut logical = Vec::new();
        for cell in row.children().filter(|n| tag(*n, W, "tc")) {
            let props = cell.children().find(|n| tag(*n, W, "tcPr"));
            let span = number(
                props.and_then(|n| n.children().find(|n| tag(*n, W, "gridSpan"))),
                1,
            )?;
            if span == 0 || span > 16384 {
                return Err("invalid DOCX cell span".into());
            }
            let merge = props.and_then(|n| n.children().find(|n| tag(*n, W, "vMerge")));
            let anchor = if let Some(merge) = merge {
                match merge.attribute((W, "val")) {
                    Some("restart") => cell,
                    None | Some("continue") => *previous
                        .get(&offset)
                        .ok_or("DOCX vertical merge has no preceding anchor")?,
                    _ => return Err("invalid DOCX vertical merge".into()),
                }
            } else {
                cell
            };
            for slot in offset..offset + span {
                mapped.insert(slot, anchor);
                logical.push(anchor);
            }
            offset += span;
        }
        if row_number + 1 == row_index {
            return logical
                .get(column - 1)
                .copied()
                .ok_or_else(|| "DOCX column out of range".into());
        }
        previous = mapped;
    }
    Err("DOCX row out of range".into())
}
fn index(v: &Value, key: &str) -> Result<usize, String> {
    v[key]
        .as_u64()
        .filter(|n| *n > 0)
        .map(|n| n as usize)
        .ok_or_else(|| format!("{key} must be a positive index"))
}
fn replace_inner(
    source: &str,
    n: Node<'_, '_>,
    content: &str,
    properties: Option<&str>,
    ns: &str,
) -> Result<String, String> {
    let range = n.range();
    let raw = &source[range.clone()];
    let open_end = raw.find('>').ok_or("invalid Office element")?;
    let header = &raw[..=open_end];
    let prefix = header
        .strip_suffix("/>")
        .map(|s| format!("{s}>"))
        .unwrap_or_else(|| header.to_string());
    let prop = properties
        .and_then(|name| n.children().find(|c| tag(*c, ns, name)))
        .map(|p| &source[p.range()])
        .unwrap_or("");
    let close = qualified(n, ns, n.tag_name().name());
    let replacement = format!("{prefix}{prop}{content}</{close}>");
    Ok(format!(
        "{}{}{}",
        &source[..range.start],
        replacement,
        &source[range.end..]
    ))
}
fn paragraph(n: Node<'_, '_>, ns: &str, value: &str) -> String {
    let p = qualified(n, ns, "p");
    let r = qualified(n, ns, "r");
    let t = qualified(n, ns, "t");
    if ns == W {
        let br = qualified(n, ns, "br");
        let runs = value
            .split('\n')
            .map(|line| format!("<{t} xml:space=\"preserve\">{}</{t}>", escape(line)))
            .collect::<Vec<_>>()
            .join(&format!("<{br}/>"));
        format!("<{p}><{r}>{runs}</{r}></{p}>")
    } else {
        value
            .split('\n')
            .map(|line| format!("<{p}><{r}><{t}>{}</{t}></{r}></{p}>", escape(line)))
            .collect()
    }
}
fn rels(z: &mut Archive, name: &str) -> Result<BTreeMap<String, String>, String> {
    let s = xml(z, name)?;
    let d = parse(&s)?;
    d.descendants()
        .filter(|n| n.tag_name().name() == "Relationship")
        .map(|n| {
            Ok((
                n.attribute("Id")
                    .ok_or("relationship ID missing")?
                    .to_string(),
                n.attribute("Target")
                    .ok_or("relationship target missing")?
                    .to_string(),
            ))
        })
        .collect()
}
fn member(base: &str, target: &str) -> Result<String, String> {
    let raw = if target.starts_with('/') {
        target.trim_start_matches('/').to_string()
    } else {
        format!("{base}/{target}")
    };
    let mut parts = Vec::new();
    for p in raw.split('/') {
        match p {
            ".." => {
                parts.pop().ok_or("Office relationship escapes archive")?;
            }
            "." | "" => {}
            _ => parts.push(p),
        }
    }
    Ok(parts.join("/"))
}
fn sheets(z: &mut Archive) -> Result<Vec<(String, String)>, String> {
    let relations = rels(z, "xl/_rels/workbook.xml.rels")?;
    let s = xml(z, "xl/workbook.xml")?;
    let d = parse(&s)?;
    d.descendants()
        .filter(|n| tag(*n, S, "sheet"))
        .map(|n| {
            let name = n.attribute("name").ok_or("sheet name missing")?;
            let id = n.attribute((R, "id")).ok_or("sheet relationship missing")?;
            Ok((
                name.to_string(),
                member("xl", relations.get(id).ok_or("sheet target missing")?)?,
            ))
        })
        .collect()
}
fn slides(z: &mut Archive) -> Result<Vec<String>, String> {
    let relations = rels(z, "ppt/_rels/presentation.xml.rels")?;
    let s = xml(z, "ppt/presentation.xml")?;
    let d = parse(&s)?;
    d.descendants()
        .filter(|n| n.tag_name().name() == "sldId")
        .map(|n| {
            let id = n.attribute((R, "id")).ok_or("slide relationship missing")?;
            member("ppt", relations.get(id).ok_or("slide target missing")?)
        })
        .collect()
}
fn encoding_label(value: &str) -> String {
    value.to_ascii_lowercase().replace('_', "-")
}
fn codec(label: &str) -> Result<&'static encoding_rs::Encoding, String> {
    let name = encoding_label(label);
    let canonical = match name.as_str() {
        "cp949" | "ms949" | "uhc" => "windows-949",
        "utf-8-sig" => "utf-8",
        _ => name.as_str(),
    };
    encoding_rs::Encoding::for_label(canonical.as_bytes())
        .ok_or_else(|| "unsupported text encoding".into())
}
pub(crate) fn decode(bytes: &[u8], encoding: &str) -> Result<String, String> {
    let label = encoding_label(encoding);
    if label == "ascii" {
        if !bytes.is_ascii() {
            return Err("non-ASCII input".into());
        }
        return String::from_utf8(bytes.to_vec()).map_err(|e| e.to_string());
    }
    if matches!(label.as_str(), "latin-1" | "latin1" | "iso-8859-1") {
        return Ok(bytes.iter().map(|b| *b as char).collect());
    }
    let (input, label) = if label == "utf-16" {
        if bytes.starts_with(b"\xff\xfe") {
            (&bytes[2..], "utf-16le")
        } else if bytes.starts_with(b"\xfe\xff") {
            (&bytes[2..], "utf-16be")
        } else {
            return Err("utf-16 input requires a BOM".into());
        }
    } else if label == "utf-8-sig" {
        (
            bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes),
            "utf-8",
        )
    } else {
        (bytes, label.as_str())
    };
    let label = match label {
        "utf-16-le" => "utf-16le",
        "utf-16-be" => "utf-16be",
        _ => label,
    };
    let (text, errors) = codec(label)?.decode_without_bom_handling(input);
    if errors {
        return Err("text decoding failed without replacement characters".into());
    }
    Ok(text.to_string())
}
pub(crate) fn encode(text: &str, encoding: &str) -> Result<Vec<u8>, String> {
    let label = encoding_label(encoding);
    if label == "ascii" {
        if !text.is_ascii() {
            return Err("non-ASCII output".into());
        }
        return Ok(text.as_bytes().to_vec());
    }
    if matches!(label.as_str(), "latin-1" | "latin1" | "iso-8859-1") {
        return text
            .chars()
            .map(|c| u8::try_from(c as u32).map_err(|_| "text cannot be encoded as Latin-1".into()))
            .collect();
    }
    if matches!(
        label.as_str(),
        "utf-16" | "utf-16le" | "utf-16-le" | "utf-16be" | "utf-16-be"
    ) {
        let mut result = Vec::new();
        if label == "utf-16" {
            result.extend_from_slice(b"\xff\xfe");
        }
        for unit in text.encode_utf16() {
            result.extend_from_slice(&if matches!(label.as_str(), "utf-16be" | "utf-16-be") {
                unit.to_be_bytes()
            } else {
                unit.to_le_bytes()
            });
        }
        return Ok(result);
    }
    let (bytes, _, errors) = codec(&label)?.encode(text);
    if errors {
        return Err("output cannot be encoded without data loss".into());
    }
    let mut result = Vec::new();
    if label == "utf-8-sig" {
        result.extend_from_slice(b"\xef\xbb\xbf");
    }
    result.extend_from_slice(&bytes);
    Ok(result)
}

fn cell_coord(cell: &str) -> Result<(usize, usize), String> {
    let letters = cell.bytes().take_while(u8::is_ascii_alphabetic).count();
    if letters == 0 || letters == cell.len() {
        return Err("A1 cell reference required".into());
    }
    let mut column = 0usize;
    for ch in cell[..letters].bytes() {
        column = column
            .checked_mul(26)
            .and_then(|n| n.checked_add((ch.to_ascii_uppercase() - b'A' + 1) as usize))
            .ok_or("cell column overflow")?;
    }
    let row: usize = cell[letters..].parse().map_err(|_| "invalid cell row")?;
    if row == 0 || row > 1048576 || column > 16384 {
        return Err("cell outside XLSX limits".into());
    }
    Ok((row, column))
}
pub fn read_file(path: &Path, args: &Value) -> Result<Value, String> {
    let size = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if !size.is_file() || size.len() > 64 * 1024 * 1024 {
        return Err("document must be a file of at most 64 MiB".into());
    }
    let encoding = args["encoding"].as_str().unwrap_or("utf-8-sig");
    let limit = args["max_chars"].as_u64().unwrap_or(50000).min(1_000_000) as usize;
    if limit == 0 {
        return Err("max_chars must be positive".into());
    }
    let extension = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let mut parts = Vec::new();
    let details = match extension.as_str() {
        "pdf" => {
            let d = lopdf::Document::load(path).map_err(|e| e.to_string())?;
            let count = d.get_pages().len();
            parts.push(pdf_extract::extract_text(path).map_err(|e| e.to_string())?);
            json!({"page_count":count})
        }
        "csv" => {
            let data = decode(&std::fs::read(path).map_err(|e| e.to_string())?, encoding)?;
            let mut reader = csv::ReaderBuilder::new()
                .has_headers(false)
                .flexible(true)
                .from_reader(data.as_bytes());
            let mut count = 0;
            for row in reader.records() {
                let row = row.map_err(|e| e.to_string())?;
                count += 1;
                parts.push(row.iter().collect::<Vec<_>>().join("\t"));
            }
            json!({"row_count":count,"encoding":encoding})
        }
        "docx" => {
            let mut z = archive(path)?;
            let s = xml(&mut z, "word/document.xml")?;
            let d = parse(&s)?;
            let b = body(&d)?;
            let ps: Vec<_> = b.children().filter(|n| tag(*n, W, "p")).collect();
            for p in &ps {
                parts.push(text(*p, W));
            }
            let ts: Vec<_> = b.children().filter(|n| tag(*n, W, "tbl")).collect();
            for t in &ts {
                for row in t.children().filter(|n| tag(*n, W, "tr")) {
                    parts.push(
                        row.children()
                            .filter(|n| tag(*n, W, "tc"))
                            .map(|c| text(c, W))
                            .collect::<Vec<_>>()
                            .join("\t"),
                    );
                }
            }
            json!({"paragraph_count":ps.len(),"table_count":ts.len()})
        }
        "pptx" => {
            let mut z = archive(path)?;
            let slides = slides(&mut z)?;
            for slide in &slides {
                let s = xml(&mut z, slide)?;
                let d = parse(&s)?;
                parts.push(
                    d.descendants()
                        .filter(|n| tag(*n, A, "p"))
                        .map(|n| text(n, A))
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
            }
            json!({"slide_count":slides.len()})
        }
        "xlsx" => {
            let mut z = archive(path)?;
            let shared = if z.file_names().any(|n| n == "xl/sharedStrings.xml") {
                let s = xml(&mut z, "xl/sharedStrings.xml")?;
                let d = parse(&s)?;
                d.descendants()
                    .filter(|n| tag(*n, S, "si"))
                    .map(|n| text(n, S))
                    .collect::<Vec<_>>()
            } else {
                vec![]
            };
            let mut info = Vec::new();
            for (title, part) in sheets(&mut z)? {
                let s = xml(&mut z, &part)?;
                let d = parse(&s)?;
                let mut rows = 0;
                for row in d.descendants().filter(|n| tag(*n, S, "row")) {
                    rows = rows.max(
                        row.attribute("r")
                            .and_then(|v| v.parse().ok())
                            .unwrap_or(rows + 1),
                    );
                    let mut values = Vec::new();
                    for c in row.children().filter(|n| tag(*n, S, "c")) {
                        let reference = c.attribute("r").ok_or("cell reference missing")?;
                        let (_, col) = cell_coord(reference)?;
                        while values.len() < col {
                            values.push(String::new());
                        }
                        let v = c
                            .children()
                            .find(|n| tag(*n, S, "v"))
                            .and_then(|n| n.text())
                            .unwrap_or("");
                        values[col - 1] = match c.attribute("t") {
                            Some("s") => shared
                                .get(
                                    v.parse::<usize>()
                                        .map_err(|_| "invalid shared string index")?,
                                )
                                .ok_or("shared string index out of range")?
                                .clone(),
                            Some("inlineStr") => text(c, S),
                            Some("b") => if v == "1" { "True" } else { "False" }.into(),
                            _ => v.to_string(),
                        };
                    }
                    parts.push(values.join("\t"));
                }
                info.push(json!({"title":title,"row_count":rows}));
            }
            json!({"sheets":info})
        }
        _ => {
            let value = decode(&std::fs::read(path).map_err(|e| e.to_string())?, encoding)?;
            parts.push(value);
            json!({"encoding":encoding})
        }
    };
    let raw = parts.join("\n");
    let truncated = raw.chars().count() > limit;
    let content: String = raw.chars().take(limit).collect();
    if matches!(extension.as_str(), "pdf" | "csv" | "docx" | "xlsx" | "pptx") {
        Ok(
            json!({"path":path,"extension":format!(".{extension}"),"text":content,"truncated":truncated,"details":details}),
        )
    } else {
        Ok(json!({"path":path,"content":content,"encoding":encoding,"truncated":truncated}))
    }
}
fn rewrite_zip(
    source: &Path,
    destination: &Path,
    part: &str,
    replacement: &str,
) -> Result<(), String> {
    let mut z = archive(source)?;
    let parent = destination.parent().ok_or("destination parent missing")?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
    {
        let mut writer = ZipWriter::new(temporary.as_file_mut());
        for i in 0..z.len() {
            let f = z.by_index(i).map_err(|e| e.to_string())?;
            if f.name() == part {
                let options = SimpleFileOptions::default()
                    .compression_method(f.compression())
                    .unix_permissions(f.unix_mode().unwrap_or(0o600));
                writer
                    .start_file(f.name(), options)
                    .map_err(|e| e.to_string())?;
                writer
                    .write_all(replacement.as_bytes())
                    .map_err(|e| e.to_string())?;
            } else {
                writer.raw_copy_file(f).map_err(|e| e.to_string())?;
            }
        }
        writer.finish().map_err(|e| e.to_string())?;
    }
    // Windows requires the original archive handle to be released before the
    // atomic replacement. Never delete the original as a rename workaround.
    drop(z);
    temporary.persist(destination).map_err(|e| e.to_string())?;
    Ok(())
}
pub(crate) fn edit_file(source: &Path, destination: &Path, args: &Value) -> Result<Value, String> {
    crate::validate_arguments(&schema(), args)?;
    if std::fs::metadata(source).map_err(|e| e.to_string())?.len() > 64 * 1024 * 1024 {
        return Err("document exceeds 64 MiB edit limit".into());
    }
    let action = &args["action"];
    let op = action["operation"]
        .as_str()
        .ok_or("document operation required")?;
    let expected = match op {
        "docx_set_paragraph" | "docx_set_table_cell" => "docx",
        "xlsx_set_cell" => "xlsx",
        "pptx_set_shape_text" => "pptx",
        "pdf_rotate_page" | "pdf_delete_page" => "pdf",
        "csv_set_cell" => "csv",
        _ => return Err("unsupported document operation".into()),
    };
    if !source
        .extension()
        .is_some_and(|s| s.eq_ignore_ascii_case(expected))
        || !destination
            .extension()
            .is_some_and(|s| s.eq_ignore_ascii_case(expected))
    {
        return Err("operation/input/output formats do not match".into());
    }
    if expected == "csv" {
        let encoding = args["encoding"].as_str().unwrap_or("utf-8-sig");
        let data = decode(&std::fs::read(source).map_err(|e| e.to_string())?, encoding)?;
        let mut reader = csv::ReaderBuilder::new()
            .has_headers(false)
            .flexible(true)
            .from_reader(data.as_bytes());
        let mut rows = reader
            .records()
            .map(|r| {
                r.map(|r| r.iter().map(str::to_owned).collect::<Vec<_>>())
                    .map_err(|e| e.to_string())
            })
            .collect::<Result<Vec<_>, _>>()?;
        let row = rows
            .get_mut(index(action, "row")? - 1)
            .ok_or("CSV row out of range")?;
        *row.get_mut(index(action, "column")? - 1)
            .ok_or("CSV column out of range")? = action["value"]
            .as_str()
            .ok_or("CSV value must be a string")?
            .to_string();
        let mut w = csv::WriterBuilder::new()
            .terminator(csv::Terminator::CRLF)
            .from_writer(vec![]);
        for row in rows {
            w.write_record(row).map_err(|e| e.to_string())?;
        }
        let bytes = w.into_inner().map_err(|e| e.to_string())?;
        let text = String::from_utf8(bytes).map_err(|e| e.to_string())?;
        let bytes = encode(&text, encoding)?;
        let mut tmp =
            tempfile::NamedTempFile::new_in(destination.parent().ok_or("parent missing")?)
                .map_err(|e| e.to_string())?;
        tmp.write_all(&bytes).map_err(|e| e.to_string())?;
        tmp.persist(destination).map_err(|e| e.to_string())?;
    } else if expected == "pdf" {
        let mut d = lopdf::Document::load(source).map_err(|e| e.to_string())?;
        let pages = d.get_pages();
        let page = u32::try_from(index(action, "page")?).map_err(|_| "PDF page index overflow")?;
        let id = *pages.get(&page).ok_or("PDF page out of range")?;
        if op == "pdf_delete_page" {
            if pages.len() <= 1 {
                return Err("cannot remove last PDF page".into());
            }
            d.delete_pages(&[page]);
        } else {
            let degrees = action["degrees"]
                .as_i64()
                .filter(|v| matches!(v, 90 | 180 | 270))
                .ok_or("rotation must be 90, 180 or 270")?;
            let old = inherited_rotation(&d, id)?;
            let p = d
                .get_object_mut(id)
                .map_err(|e| e.to_string())?
                .as_dict_mut()
                .map_err(|e| e.to_string())?;
            p.set("Rotate", (old + degrees) % 360);
        }
        let mut temp =
            tempfile::NamedTempFile::new_in(destination.parent().ok_or("parent missing")?)
                .map_err(|e| e.to_string())?;
        d.save_to(temp.as_file_mut()).map_err(|e| e.to_string())?;
        temp.persist(destination).map_err(|e| e.to_string())?;
    } else {
        let mut z = archive(source)?;
        let part = match expected {
            "docx" => "word/document.xml".into(),
            "xlsx" => {
                let sheet = action["sheet"].as_str().ok_or("sheet name required")?;
                sheets(&mut z)?
                    .into_iter()
                    .find(|(n, _)| n == sheet)
                    .ok_or("worksheet not found")?
                    .1
            }
            "pptx" => slides(&mut z)?
                .get(index(action, "slide")? - 1)
                .ok_or("slide out of range")?
                .clone(),
            _ => unreachable!(),
        };
        let raw = xml(&mut z, &part)?;
        let d = parse(&raw)?;
        let changed = if expected == "docx" {
            let b = body(&d)?;
            let text = action["text"].as_str().ok_or("text required")?;
            if op == "docx_set_paragraph" {
                let n = nth(
                    b.children().filter(|n| tag(*n, W, "p")),
                    index(action, "paragraph")?,
                    "paragraph",
                )?;
                let full = paragraph(n, W, text);
                let inner = full.split_once('>').unwrap().1.rsplit_once("</").unwrap().0;
                replace_inner(&raw, n, inner, Some("pPr"), W)?
            } else {
                let table = nth(
                    b.children().filter(|n| tag(*n, W, "tbl")),
                    index(action, "table")?,
                    "table",
                )?;
                let cell = word_cell(table, index(action, "row")?, index(action, "column")?)?;
                replace_inner(&raw, cell, &paragraph(cell, W, text), Some("tcPr"), W)?
            }
        } else if expected == "pptx" {
            let tree = d
                .descendants()
                .find(|n| n.tag_name().name() == "spTree")
                .ok_or("slide shape tree missing")?;
            let shape = nth(
                tree.children().filter(|n| {
                    n.is_element()
                        && !matches!(n.tag_name().name(), "nvGrpSpPr" | "grpSpPr" | "extLst")
                }),
                index(action, "shape")?,
                "shape",
            )?;
            let body = shape
                .children()
                .find(|n| n.tag_name().name() == "txBody")
                .ok_or("shape has no text frame")?;
            let props = body
                .children()
                .filter(|n| matches!(n.tag_name().name(), "bodyPr" | "lstStyle"))
                .map(|n| &raw[n.range()])
                .collect::<String>();
            let paragraphs = paragraph(body, A, action["text"].as_str().ok_or("text required")?);
            replace_inner(
                &raw,
                body,
                &format!("{props}{paragraphs}"),
                None,
                body.tag_name().namespace().unwrap_or(""),
            )?
        } else {
            let reference = action["cell"]
                .as_str()
                .ok_or("cell required")?
                .to_ascii_uppercase();
            let (row_no, column_no) = cell_coord(&reference)?;
            let data = d
                .descendants()
                .find(|n| tag(*n, S, "sheetData"))
                .ok_or("sheetData missing")?;
            let value = action.get("value").ok_or("cell value required")?;
            let q = |name| qualified(data, S, name);
            let mut cell = if value.is_null() {
                format!("<{} r=\"{reference}\"/>", q("c"))
            } else if let Some(v) = value.as_str() {
                if let Some(f) = v.strip_prefix('=') {
                    format!(
                        "<{} r=\"{reference}\"><{}>{}</{}></{}>",
                        q("c"),
                        q("f"),
                        escape(f),
                        q("f"),
                        q("c")
                    )
                } else {
                    format!("<{} r=\"{reference}\" t=\"inlineStr\"><{}><{} xml:space=\"preserve\">{}</{}></{}></{}>",q("c"),q("is"),q("t"),escape(v),q("t"),q("is"),q("c"))
                }
            } else if value.is_number() || value.is_boolean() {
                format!(
                    "<{} r=\"{reference}\"{}><{}>{}</{}></{}>",
                    q("c"),
                    if value.is_boolean() { " t=\"b\"" } else { "" },
                    q("v"),
                    if let Some(v) = value.as_bool() {
                        if v { "1" } else { "0" }.into()
                    } else {
                        value.to_string()
                    },
                    q("v"),
                    q("c")
                )
            } else {
                return Err("unsupported XLSX value".into());
            };
            if let Some(existing) = data
                .descendants()
                .find(|n| tag(*n, S, "c") && n.attribute("r") == Some(reference.as_str()))
            {
                let preserved = existing
                    .attributes()
                    .filter(|a| a.name() != "r" && a.name() != "t")
                    .map(|a| format!(" {}=\"{}\"", a.name(), escape(a.value())))
                    .collect::<String>();
                let end = cell.find('>').ok_or("invalid new cell")?;
                let insertion = if cell.as_bytes()[end - 1] == b'/' {
                    end - 1
                } else {
                    end
                };
                cell.insert_str(insertion, &preserved);
                let range = existing.range();
                format!("{}{}{}", &raw[..range.start], cell, &raw[range.end..])
            } else if let Some(row) = data.children().find(|n| {
                tag(*n, S, "row")
                    && n.attribute("r").and_then(|s| s.parse::<usize>().ok()) == Some(row_no)
            }) {
                if let Some(later) = row.children().find(|n| {
                    tag(*n, S, "c")
                        && n.attribute("r")
                            .and_then(|r| cell_coord(r).ok())
                            .is_some_and(|(_, col)| col > column_no)
                }) {
                    let at = later.range().start;
                    format!("{}{}{}", &raw[..at], cell, &raw[at..])
                } else {
                    let range = row.range();
                    let row_xml = &raw[range.clone()];
                    let changed = if let Some(i) = row_xml.rfind("</") {
                        format!("{}{}{}", &row_xml[..i], cell, &row_xml[i..])
                    } else {
                        let header = row_xml.strip_suffix("/>").ok_or("invalid row")?;
                        format!("{header}>{cell}</{}>", q("row"))
                    };
                    format!("{}{}{}", &raw[..range.start], changed, &raw[range.end..])
                }
            } else {
                let new_row = format!("<{} r=\"{row_no}\">{cell}</{}>", q("row"), q("row"));
                let end = data.range().end;
                let close = data
                    .children()
                    .find(|n| {
                        tag(*n, S, "row")
                            && n.attribute("r")
                                .and_then(|r| r.parse::<usize>().ok())
                                .is_some_and(|r| r > row_no)
                    })
                    .map(|n| n.range().start)
                    .or_else(|| {
                        raw[data.range()]
                            .rfind("</")
                            .map(|v| data.range().start + v)
                    })
                    .unwrap_or(end);
                if raw[data.range()].ends_with("/>") {
                    replace_inner(&raw, data, &new_row, None, S)?
                } else {
                    format!("{}{}{}", &raw[..close], new_row, &raw[close..])
                }
            }
        };
        drop(d);
        drop(z);
        let changed = if expected == "xlsx" {
            refresh_dimension(&changed)?
        } else {
            changed
        };
        rewrite_zip(source, destination, &part, &changed)?;
    }
    Ok(
        json!({"path":destination,"source_path":source,"operation":op,"bytes":std::fs::metadata(destination).map_err(|e|e.to_string())?.len()}),
    )
}
fn inherited_rotation(d: &lopdf::Document, mut id: lopdf::ObjectId) -> Result<i64, String> {
    let mut seen = std::collections::HashSet::new();
    loop {
        if !seen.insert(id) {
            return Err("cycle in PDF page parents".into());
        }
        let node = d
            .get_object(id)
            .map_err(|e| e.to_string())?
            .as_dict()
            .map_err(|e| e.to_string())?;
        if let Ok(rotation) = node.get(b"Rotate") {
            return rotation.as_i64().map_err(|e| e.to_string());
        }
        match node.get(b"Parent").ok().and_then(|p| p.as_reference().ok()) {
            Some(parent) => id = parent,
            None => return Ok(0),
        }
    }
}
fn a1(row: usize, mut column: usize) -> String {
    let mut letters = Vec::new();
    while column > 0 {
        column -= 1;
        letters.push((b'A' + (column % 26) as u8) as char);
        column /= 26;
    }
    format!("{}{row}", letters.iter().rev().collect::<String>())
}
fn refresh_dimension(source: &str) -> Result<String, String> {
    let d = parse(source)?;
    let Some(dimension) = d.descendants().find(|n| tag(*n, S, "dimension")) else {
        return Ok(source.to_string());
    };
    let mut bounds = (usize::MAX, usize::MAX, 0, 0);
    for c in d.descendants().filter(|n| tag(*n, S, "c")) {
        if let Some(r) = c.attribute("r") {
            let (row, col) = cell_coord(r)?;
            bounds.0 = bounds.0.min(row);
            bounds.1 = bounds.1.min(col);
            bounds.2 = bounds.2.max(row);
            bounds.3 = bounds.3.max(col);
        }
    }
    let reference = if bounds.2 == 0 {
        "A1".into()
    } else {
        format!("{}:{}", a1(bounds.0, bounds.1), a1(bounds.2, bounds.3))
    };
    let q = qualified(dimension, S, "dimension");
    let replacement = format!("<{q} ref=\"{reference}\"/>");
    let range = dimension.range();
    Ok(format!(
        "{}{}{}",
        &source[..range.start],
        replacement,
        &source[range.end..]
    ))
}
/// Shared argument shape; exact operation validation is performed before writes.
pub(crate) fn schema() -> Value {
    let mut variants = Vec::new();
    for (op, fields) in [
        (
            "docx_set_paragraph",
            json!({"paragraph":{"type":"integer","minimum":1},"text":{"type":"string"}}),
        ),
        (
            "docx_set_table_cell",
            json!({"table":{"type":"integer","minimum":1},"row":{"type":"integer","minimum":1},"column":{"type":"integer","minimum":1},"text":{"type":"string"}}),
        ),
        (
            "xlsx_set_cell",
            json!({"sheet":{"type":"string","minLength":1},"cell":{"type":"string","minLength":1},"value":{"type":["string","number","boolean","null"]}}),
        ),
        (
            "pptx_set_shape_text",
            json!({"slide":{"type":"integer","minimum":1},"shape":{"type":"integer","minimum":1},"text":{"type":"string"}}),
        ),
        (
            "pdf_rotate_page",
            json!({"page":{"type":"integer","minimum":1},"degrees":{"type":"integer","enum":[90,180,270]}}),
        ),
        (
            "pdf_delete_page",
            json!({"page":{"type":"integer","minimum":1}}),
        ),
        (
            "csv_set_cell",
            json!({"row":{"type":"integer","minimum":1},"column":{"type":"integer","minimum":1},"value":{"type":"string"}}),
        ),
    ] {
        let mut fields = fields.as_object().unwrap().clone();
        fields.insert("operation".into(), json!({"type":"string","const":op}));
        let required: Vec<_> = fields.keys().cloned().collect();
        variants.push(json!({"type":"object","properties":fields,"required":required,"additionalProperties":false}));
    }
    json!({"type":"object","properties":{"path":{"type":"string","minLength":1},"action":{"oneOf":variants},"output_path":{"type":["string","null"]},"encoding":{"type":"string"}},"required":["path","action"],"additionalProperties":false})
}
pub(crate) fn edit_paths(
    ws: &Workspace,
    args: &Value,
) -> Result<(std::path::PathBuf, std::path::PathBuf), String> {
    let source = ws.path(args["path"].as_str().ok_or("path required")?)?;
    let destination = if let Some(path) = args["output_path"].as_str() {
        ws.path(path)?
    } else {
        source.clone()
    };
    if !source.is_file() || !destination.parent().is_some_and(Path::is_dir) {
        return Err("source or destination directory missing".into());
    }
    Ok((source, destination))
}
