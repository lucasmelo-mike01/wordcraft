//! WordCraft DOCX reader and writer (ECMA-376 / ISO/IEC 29500 WordprocessingML).
//!
//! Delegates file-format parsing and serialization to `craft-docx`, adapting
//! between the shared `craft-wordmodel` and WordCraft's application document model.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

use std::borrow::Cow;

use wordcraft_doc::section::MAX_PAGE_SIDE;
use wordcraft_doc::{Block, Document, SectionProps};

mod fit;
mod model_bridge;

pub use craft_docx::{
    DEFAULT_SPIN_COUNT, DocxError, EmbeddedFont, Flavor, MAX_PASSWORD_CHARS, MAX_SOURCES, MAX_XML_FILE, PASSWORD_REQUIRED, PasswordCheck,
    WRONG_PASSWORD, XmlKind, check_password, check_protection_password, encrypt, encrypt_standard_for_tests, encrypt_with_spin_count, package_title,
    protection_hash, sniff_xml,
};

/// `craft-docx` caps lengths (including `w:pgSz`) at 200" (14,400 pt), below WordCraft's 600 cm limit.
const CRAFT_MAX_LEN_PT: f32 = 14_400.0;
const MIN_DOCX_PAGE_SIDE: f32 = 36.0;
const MAX_DOCX_ZIP_ENTRIES: u64 = 20_000;
const MAX_DOCX_ZIP_BYTES: u64 = 512 << 20;
const MAX_DOCX_PART_BYTES: u64 = 128 << 20;
const MAX_XML_STACK: usize = 512;

pub fn decrypt(bytes: &[u8], password: Option<&str>) -> Result<Vec<u8>, DocxError> {
    wordcraft_doc::cfb_guard::check(bytes).map_err(DocxError::Xml)?;
    craft_docx::decrypt(bytes, password)
}

pub fn is_encrypted(bytes: &[u8]) -> bool {
    wordcraft_doc::cfb_guard::check(bytes).is_ok() && craft_docx::is_encrypted(bytes)
}

pub use model_bridge::{from_shared_model, to_shared_model};

/// An alternative format chunk's content, as a [`ChunkImporter`] gets it.
pub struct AltChunk<'a> {
    pub content_type: &'a str,
    pub part: &'a str,
    pub bytes: &'a [u8],
}

/// Turns a chunk into a document; `None` leaves the chunk out.
pub type ChunkImporter<'a> = &'a dyn Fn(&AltChunk) -> Option<Document>;

/// How [`read_with`] reads a package.
#[derive(Clone, Copy, Default)]
pub struct ReadOptions<'a> {
    pub password: Option<&'a str>,
    pub chunks: Option<ChunkImporter<'a>>,
}

/// Read a package into WordCraft's document model.
pub fn read(bytes: &[u8]) -> Result<Document, DocxError> {
    read_with(bytes, &Default::default())
}

/// Read a package with a password.
pub fn read_with_password(bytes: &[u8], password: Option<&str>) -> Result<Document, DocxError> {
    read_with(bytes, &ReadOptions { password, ..Default::default() })
}

/// Read a package with options.
pub fn read_with(bytes: &[u8], opts: &ReadOptions) -> Result<Document, DocxError> {
    let bridge_importer = |shared_chunk: &craft_docx::AltChunk| -> Option<craft_wordmodel::Document> {
        let importer = opts.chunks?;
        let chunk = AltChunk { content_type: shared_chunk.content_type, part: shared_chunk.part, bytes: shared_chunk.bytes };
        let doc = importer(&chunk)?;
        to_shared_model(&doc).ok()
    };

    let shared_opts =
        craft_docx::ReadOptions { password: opts.password, chunks: opts.chunks.as_ref().map(|_| &bridge_importer as craft_docx::ChunkImporter) };

    let shared = craft_docx::read_with(bytes, &shared_opts)?;
    let mut doc = from_shared_model(shared)?;
    if doc_has_clamped_page_side(&doc) {
        recover_docx_package_page_sizes(bytes, opts.password, &mut doc);
    }
    Ok(doc)
}

/// Read a Word XML file (`.xml`).
pub fn read_xml(bytes: &[u8]) -> Result<Document, DocxError> {
    let shared = craft_docx::read_xml(bytes)?;
    let mut doc = from_shared_model(shared)?;
    if doc_has_clamped_page_side(&doc) {
        recover_xml_page_sizes(bytes, &mut doc);
    }
    Ok(doc)
}

/// Write a document as `.docx`.
pub fn write(doc: &Document) -> Result<Vec<u8>, DocxError> {
    write_as(doc, Flavor::Document)
}

/// Write a document with a specific package flavor.
pub fn write_as(doc: &Document, flavor: Flavor) -> Result<Vec<u8>, DocxError> {
    let shared = to_shared_model(doc)?;
    let bytes = craft_docx::write_as(&shared, flavor)?;
    if !doc_exceeds_craft_max(doc) {
        return Ok(bytes);
    }
    patch_docx_zip_page_sizes(&bytes, doc)
}

/// Write a document as a Flat OPC XML file.
pub fn write_flat(doc: &Document) -> Result<Vec<u8>, DocxError> {
    let shared = to_shared_model(doc)?;
    let bytes = craft_docx::write_flat(&shared)?;
    if !doc_exceeds_craft_max(doc) {
        return Ok(bytes);
    }
    Ok(patch_flat_opc_page_sizes(&bytes, doc))
}

/// Write a document as Word 2003 XML.
pub fn write_wordml2003(doc: &Document) -> Result<Vec<u8>, DocxError> {
    let shared = to_shared_model(doc)?;
    craft_docx::write_wordml2003(&shared)
}

/// Draw a chart.
pub fn chart_items(spec: &wordcraft_doc::chart::ChartSpec, theme: &[wordcraft_doc::Rgb], w: f32, h: f32) -> Vec<wordcraft_doc::graphic::GraphicItem> {
    let (Ok(shared_spec), Ok(shared_theme)) = (
        model_bridge::convert_ref::<_, craft_wordmodel::chart::ChartSpec>(spec),
        model_bridge::convert_ref::<_, Vec<craft_wordmodel::props::Rgb>>(theme),
    ) else {
        return Vec::new();
    };
    let shared_items = craft_docx::chart_items(&shared_spec, &shared_theme, w, h);
    model_bridge::convert(shared_items).unwrap_or_default()
}

/// Write a chart part.
pub fn chart_xml(spec: &wordcraft_doc::chart::ChartSpec) -> Vec<u8> {
    let Ok(shared_spec) = model_bridge::convert_ref(spec) else {
        return Vec::new();
    };
    craft_docx::chart_xml(&shared_spec).into_bytes()
}

/// Draw SmartArt.
pub fn smart_art_items(
    spec: &wordcraft_doc::smart_art::SmartArtSpec,
    theme: &[wordcraft_doc::Rgb],
    w: f32,
    h: f32,
) -> Vec<wordcraft_doc::graphic::GraphicItem> {
    let (Ok(shared_spec), Ok(shared_theme)) = (
        model_bridge::convert_ref::<_, craft_wordmodel::smart_art::SmartArtSpec>(spec),
        model_bridge::convert_ref::<_, Vec<craft_wordmodel::props::Rgb>>(theme),
    ) else {
        return Vec::new();
    };
    let shared_items = craft_docx::smart_art_items(&shared_spec, &shared_theme, w, h);
    model_bridge::convert(shared_items).unwrap_or_default()
}

/// Read bibliography sources from a `b:Sources` file.
pub fn read_sources(bytes: &[u8]) -> Result<Sources, DocxError> {
    let shared = craft_docx::read_sources(bytes)?;
    Ok(Sources { sources: model_bridge::convert(shared.sources).map_err(|e| DocxError::Xml(e.to_string()))?, style: shared.style })
}

/// The font files embedded in the document's font table.
pub fn embedded_fonts(doc: &Document) -> Vec<EmbeddedFont> {
    let mut shared = craft_wordmodel::Document::new();
    shared.passthrough = doc.passthrough.clone();
    craft_docx::embedded_fonts(&shared)
}

/// A `b:Sources` document read into the document model.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Sources {
    pub sources: Vec<wordcraft_doc::Source>,
    pub style: Option<String>,
}

// ---------------------------------------------------------------------------
// 600 cm page-side preservation around `craft-docx`'s 14,400 pt clamp
// ---------------------------------------------------------------------------

fn section_side_matches(s: &SectionProps, pred: impl Fn(f32) -> bool) -> bool {
    let mut cur = Some(s);
    for _ in 0..8 {
        let Some(sec) = cur else { break };
        if pred(sec.page_w) || pred(sec.page_h) {
            return true;
        }
        cur = sec.fmt_change.as_deref().map(|ch| &ch.old);
    }
    false
}

fn doc_exceeds_craft_max(doc: &Document) -> bool {
    let over = |v: f32| v.is_finite() && v > CRAFT_MAX_LEN_PT;
    doc.sections().iter().any(|(_, s)| section_side_matches(s, over))
}

fn doc_has_clamped_page_side(doc: &Document) -> bool {
    let clamped = |v: f32| v.is_finite() && v >= CRAFT_MAX_LEN_PT;
    doc.sections().iter().any(|(_, s)| section_side_matches(s, clamped))
}

fn clamp_docx_side(v: f32) -> f32 {
    if v.is_finite() { v.clamp(MIN_DOCX_PAGE_SIDE, MAX_PAGE_SIDE) } else { MIN_DOCX_PAGE_SIDE }
}

fn page_twips_str(pt: f32) -> String {
    let clamped = clamp_docx_side(pt);
    let twips = (f64::from(clamped) * 20.0).round();
    (twips as i64).to_string()
}

fn patch_docx_zip_page_sizes(bytes: &[u8], doc: &Document) -> Result<Vec<u8>, DocxError> {
    let limits = craft_zip::Limits { max_entries: MAX_DOCX_ZIP_ENTRIES, max_total_bytes: MAX_DOCX_ZIP_BYTES };
    let mut archive = craft_zip::Archive::open(bytes, limits).map_err(|e| DocxError::Xml(e.to_string()))?;
    let names: Vec<String> = archive.names().map(|n| n.into_owned()).collect();
    let mut writer = craft_zip::Writer::new();
    for name in names {
        let Some(entry) = archive.read(&name, MAX_DOCX_PART_BYTES).map_err(|e| DocxError::Xml(e.to_string()))? else {
            continue;
        };
        if name.eq_ignore_ascii_case("word/document.xml")
            && let Some(xml) = decode_xml_bytes(&entry)
        {
            let patched = patch_document_xml_page_sizes(&xml, doc);
            writer.add(&name, patched.as_bytes(), craft_zip::Compression::Deflated).map_err(|e| DocxError::Xml(e.to_string()))?;
        } else {
            writer.add(&name, &entry, craft_zip::Compression::Deflated).map_err(|e| DocxError::Xml(e.to_string()))?;
        }
    }
    writer.finish().map_err(|e| DocxError::Xml(e.to_string()))
}

fn patch_flat_opc_page_sizes(bytes: &[u8], doc: &Document) -> Vec<u8> {
    let Some(xml) = decode_xml_bytes(bytes) else {
        return bytes.to_vec();
    };
    let Some((start, end)) = find_flat_opc_part_xml(&xml, "word/document.xml") else {
        return bytes.to_vec();
    };
    let Some(doc_slice) = xml.get(start..end) else {
        return bytes.to_vec();
    };
    let patched = patch_document_xml_page_sizes(doc_slice, doc);
    if patched == doc_slice {
        return bytes.to_vec();
    }
    let mut out = String::with_capacity(xml.len() + patched.len().saturating_sub(doc_slice.len()));
    if let Some(head) = xml.get(..start) {
        out.push_str(head);
    }
    out.push_str(&patched);
    if let Some(tail) = xml.get(end..) {
        out.push_str(tail);
    }
    out.into_bytes()
}

fn recover_docx_package_page_sizes(bytes: &[u8], password: Option<&str>, doc: &mut Document) {
    let decrypted;
    let zip_bytes = if is_encrypted(bytes) {
        let Ok(plain) = decrypt(bytes, password) else { return };
        decrypted = plain;
        decrypted.as_slice()
    } else {
        bytes
    };
    let limits = craft_zip::Limits { max_entries: MAX_DOCX_ZIP_ENTRIES, max_total_bytes: MAX_DOCX_ZIP_BYTES };
    let Ok(mut archive) = craft_zip::Archive::open(zip_bytes, limits) else { return };
    let target = zip_main_part_path(&mut archive);
    let names: Vec<String> = archive.names().map(|n| n.into_owned()).collect();
    let Some(actual) = names.into_iter().find(|n| n.eq_ignore_ascii_case(&target)) else { return };
    let Ok(Some(entry)) = archive.read(&actual, MAX_DOCX_PART_BYTES) else { return };
    let Some(xml) = decode_xml_bytes(&entry) else { return };
    let raw = parse_document_page_sizes(&xml);
    apply_raw_page_sizes(doc, &raw);
}

fn zip_main_part_path(archive: &mut craft_zip::Archive<'_>) -> String {
    if let Ok(Some(rels)) = archive.read("_rels/.rels", MAX_DOCX_PART_BYTES)
        && let Some(xml) = decode_xml_bytes(&rels)
        && let Some(target) = find_office_document_target(&xml)
    {
        return target;
    }
    "word/document.xml".to_string()
}

fn recover_xml_page_sizes(bytes: &[u8], doc: &mut Document) {
    let Some(xml) = decode_xml_bytes(bytes) else { return };
    let doc_slice = match sniff_xml(bytes) {
        XmlKind::FlatOpc => {
            let rels_target = find_flat_opc_part_xml(&xml, "_rels/.rels").and_then(|(s, e)| xml.get(s..e)).and_then(find_office_document_target);
            let part_name = rels_target.as_deref().unwrap_or("word/document.xml");
            let Some((s, e)) = find_flat_opc_part_xml(&xml, part_name) else { return };
            let Some(slice) = xml.get(s..e) else { return };
            slice
        }
        XmlKind::WordMl2003 => xml.as_ref(),
        XmlKind::Other => return,
    };
    let raw = parse_document_page_sizes(doc_slice);
    apply_raw_page_sizes(doc, &raw);
}

fn find_office_document_target(rels_xml: &str) -> Option<String> {
    let mut pos = 0usize;
    while let Some((_, next_pos, inner)) = next_tag(rels_xml, pos) {
        pos = next_pos;
        let (is_end, _, qname, attrs_part) = split_tag(inner);
        if is_end || local_name(qname) != "Relationship" {
            continue;
        }
        let mut is_office_doc = false;
        let mut target: Option<&str> = None;
        for a in parse_attrs(attrs_part) {
            match local_name(a.key) {
                "Type" if a.val.ends_with("/officeDocument") => is_office_doc = true,
                "Target" => target = Some(a.val),
                _ => {}
            }
        }
        if is_office_doc && let Some(t) = target {
            let cleaned = t.trim().trim_start_matches(['/', '\\']).replace('\\', "/");
            if !cleaned.is_empty() {
                return Some(cleaned);
            }
        }
    }
    None
}

fn find_flat_opc_part_xml(flat_xml: &str, part_name: &str) -> Option<(usize, usize)> {
    let want = part_name.trim_start_matches('/');
    let mut pos = 0usize;
    let mut depth = 0usize;
    let mut in_target_part = false;
    let mut xml_data_start: Option<usize> = None;

    while let Some((lt, next_pos, inner)) = next_tag(flat_xml, pos) {
        pos = next_pos;
        let (is_end, is_empty, qname, attrs_part) = split_tag(inner);
        let loc = local_name(qname);
        if is_end {
            if in_target_part
                && depth == 3
                && loc == "xmlData"
                && let Some(start) = xml_data_start
            {
                return Some((start, lt));
            }
            if depth == 2 && loc == "part" {
                in_target_part = false;
                xml_data_start = None;
            }
            depth = depth.saturating_sub(1);
            continue;
        }
        let new_depth = depth + 1;
        if new_depth == 2 && loc == "part" {
            let name = parse_attrs(attrs_part).into_iter().find(|a| local_name(a.key) == "name").map(|a| a.val);
            in_target_part = name.is_some_and(|n| n.trim_start_matches('/').eq_ignore_ascii_case(want));
        } else if in_target_part && new_depth == 3 && loc == "xmlData" && !is_empty {
            xml_data_start = Some(next_pos);
        }
        if !is_empty {
            depth = new_depth;
        } else if new_depth == 2 && loc == "part" {
            in_target_part = false;
            xml_data_start = None;
        }
    }
    None
}

#[derive(Clone, Copy, Default)]
struct RawSectionSize {
    w: Option<f32>,
    h: Option<f32>,
    old_w: Option<f32>,
    old_h: Option<f32>,
}

#[derive(Default)]
struct ParsedDocSizes {
    para_sections: Vec<RawSectionSize>,
    body_section: Option<RawSectionSize>,
}

fn parse_document_page_sizes(xml: &str) -> ParsedDocSizes {
    let mut out = ParsedDocSizes::default();
    let mut stack: Vec<String> = Vec::new();
    let mut current_para: Option<RawSectionSize> = None;
    let mut current_body: Option<RawSectionSize> = None;
    let mut active_kind: Option<(bool, bool)> = None; // (is_body, in_change)

    let mut pos = 0usize;
    while let Some((_, next_pos, inner)) = next_tag(xml, pos) {
        pos = next_pos;
        let (is_end, is_empty, qname, attrs_part) = split_tag(inner);
        let loc = local_name(qname);
        if is_end {
            if loc == "sectPr" {
                let parent = stack.get(stack.len().saturating_sub(2)).map(String::as_str);
                if parent == Some("sectPrChange") {
                    if let Some((_, ref mut in_chg)) = active_kind {
                        *in_chg = false;
                    }
                } else if let Some((is_body, _)) = active_kind.take() {
                    if is_body {
                        if let Some(b) = current_body.take() {
                            out.body_section = Some(b);
                        }
                    } else if let Some(p) = current_para.take() {
                        out.para_sections.push(p);
                    }
                }
            }
            if stack.last().is_some_and(|s| s == loc) {
                stack.pop();
            } else if let Some(idx) = stack.iter().rposition(|s| s == loc) {
                stack.truncate(idx);
            }
            continue;
        }

        let skip_story = stack.iter().any(|s| matches!(s.as_str(), "txbxContent" | "Fallback" | "tbl"));
        if !skip_story && loc == "sectPr" && !is_empty && stack.len() < MAX_XML_STACK {
            let parent = stack.last().map(String::as_str);
            match parent {
                Some("sectPrChange") => {
                    if let Some((_, ref mut in_chg)) = active_kind {
                        *in_chg = true;
                    }
                }
                Some("pPr") if active_kind.is_none() => {
                    current_para = Some(RawSectionSize::default());
                    active_kind = Some((false, false));
                }
                Some("body" | "sect") if active_kind.is_none() => {
                    current_body = Some(RawSectionSize::default());
                    active_kind = Some((true, false));
                }
                _ => {}
            }
        } else if !skip_story
            && loc == "pgSz"
            && stack.last().map(String::as_str) == Some("sectPr")
            && let Some((is_body, in_change)) = active_kind
        {
            let mut w = None;
            let mut h = None;
            for a in parse_attrs(attrs_part) {
                match local_name(a.key) {
                    "w" => w = parse_page_measure(&unescape_xml(a.val)),
                    "h" => h = parse_page_measure(&unescape_xml(a.val)),
                    _ => {}
                }
            }
            let slot = if is_body { current_body.as_mut() } else { current_para.as_mut() };
            if let Some(s) = slot {
                if in_change {
                    s.old_w = s.old_w.or(w);
                    s.old_h = s.old_h.or(h);
                } else {
                    s.w = s.w.or(w);
                    s.h = s.h.or(h);
                }
            }
        }

        if !is_empty && stack.len() < MAX_XML_STACK {
            stack.push(loc.to_string());
        }
    }
    out
}

fn apply_raw_page_sizes(doc: &mut Document, raw: &ParsedDocSizes) {
    let apply_one = |sec: &mut SectionProps, w: Option<f32>, h: Option<f32>| {
        if sec.page_w >= CRAFT_MAX_LEN_PT
            && let Some(rw) = w
        {
            sec.page_w = clamp_docx_side(rw);
        }
        if sec.page_h >= CRAFT_MAX_LEN_PT
            && let Some(rh) = h
        {
            sec.page_h = clamp_docx_side(rh);
        }
    };

    let mut para_idx = 0usize;
    for b in &mut doc.body {
        let needs = matches!(&**b, Block::Para(p) if p.section.as_deref().is_some_and(|s| section_side_matches(s, |v| v >= CRAFT_MAX_LEN_PT)));
        if let Block::Para(p) = &**b
            && p.section.is_some()
        {
            if needs
                && let Some(r) = raw.para_sections.get(para_idx).copied()
                && let Block::Para(pm) = std::sync::Arc::make_mut(b)
                && let Some(sec) = pm.section.as_deref_mut()
            {
                apply_one(sec, r.w, r.h);
                if let Some(ch) = sec.fmt_change.as_deref_mut() {
                    apply_one(&mut ch.old, r.old_w, r.old_h);
                }
            }
            para_idx += 1;
        }
    }

    if let Some(r) = raw.body_section {
        apply_one(&mut doc.last_section, r.w, r.h);
        if let Some(ch) = doc.last_section.fmt_change.as_deref_mut() {
            apply_one(&mut ch.old, r.old_w, r.old_h);
        }
    }
}

fn patch_document_xml_page_sizes(xml: &str, doc: &Document) -> String {
    let para_secs: Vec<&SectionProps> = doc.body.iter().filter_map(|b| b.as_para()).filter_map(|p| p.section.as_deref()).collect();
    let last_sec = &doc.last_section;

    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    let mut stack: Vec<String> = Vec::new();
    let mut para_idx = 0usize;
    let mut active_sec: Option<(&SectionProps, bool)> = None; // (section, in_change)

    let mut pos = 0usize;
    while let Some((lt, next_pos, inner)) = next_tag(xml, pos) {
        pos = next_pos;
        let (is_end, is_empty, qname, _) = split_tag(inner);
        let loc = local_name(qname);
        if is_end {
            if loc == "sectPr" {
                let parent = stack.get(stack.len().saturating_sub(2)).map(String::as_str);
                if parent == Some("sectPrChange") {
                    if let Some((_, ref mut in_chg)) = active_sec {
                        *in_chg = false;
                    }
                } else {
                    active_sec = None;
                }
            }
            if stack.last().is_some_and(|s| s == loc) {
                stack.pop();
            } else if let Some(idx) = stack.iter().rposition(|s| s == loc) {
                stack.truncate(idx);
            }
            continue;
        }

        let skip_story = stack.iter().any(|s| matches!(s.as_str(), "txbxContent" | "Fallback" | "tbl"));
        if !skip_story && loc == "sectPr" && !is_empty && stack.len() < MAX_XML_STACK {
            let parent = stack.last().map(String::as_str);
            match parent {
                Some("sectPrChange") => {
                    if let Some((_, ref mut in_chg)) = active_sec {
                        *in_chg = true;
                    }
                }
                Some("pPr") if active_sec.is_none() => {
                    if let Some(&sec) = para_secs.get(para_idx) {
                        active_sec = Some((sec, false));
                    }
                    para_idx += 1;
                }
                Some("body") if active_sec.is_none() => {
                    active_sec = Some((last_sec, false));
                }
                _ => {}
            }
        } else if !skip_story
            && loc == "pgSz"
            && stack.last().map(String::as_str) == Some("sectPr")
            && let Some((sec, in_change)) = active_sec
        {
            let target = if in_change { sec.fmt_change.as_deref().map(|c| &c.old) } else { Some(sec) };
            if let Some(s) = target
                && ((s.page_w.is_finite() && s.page_w > CRAFT_MAX_LEN_PT) || (s.page_h.is_finite() && s.page_h > CRAFT_MAX_LEN_PT))
                && let Some(tag_text) = xml.get(lt..next_pos)
            {
                let patched_tag = rewrite_pg_sz_tag(tag_text, s);
                if patched_tag != tag_text {
                    replacements.push((lt, next_pos, patched_tag));
                }
            }
        }

        if !is_empty && stack.len() < MAX_XML_STACK {
            stack.push(loc.to_string());
        }
    }

    if replacements.is_empty() {
        return xml.to_string();
    }
    let mut out = String::with_capacity(xml.len() + 64);
    let mut cursor = 0usize;
    for (start, end, rep) in replacements {
        if let Some(chunk) = xml.get(cursor..start) {
            out.push_str(chunk);
        }
        out.push_str(&rep);
        cursor = end;
    }
    if let Some(tail) = xml.get(cursor..) {
        out.push_str(tail);
    }
    out
}

fn rewrite_pg_sz_tag(tag_text: &str, sec: &SectionProps) -> String {
    let w_val = page_twips_str(sec.page_w);
    let h_val = page_twips_str(sec.page_h);
    let inner = tag_text.strip_prefix('<').and_then(|s| s.strip_suffix('>')).unwrap_or("");
    let body = inner.trim_end().strip_suffix('/').unwrap_or(inner);
    let body_trim_len = body.len() - body.trim_start().len();
    let body_trim = body.get(body_trim_len..).unwrap_or("");
    let name_end = body_trim.find(|c: char| c.is_ascii_whitespace()).unwrap_or(body_trim.len());
    let attrs_offset_in_tag = 1usize + body_trim_len + name_end;
    let attrs_part = body_trim.get(name_end..).unwrap_or("");
    let mut w_span: Option<(usize, usize)> = None;
    let mut h_span: Option<(usize, usize)> = None;

    for a in parse_attrs(attrs_part) {
        let abs_start = attrs_offset_in_tag + a.val_start;
        let abs_end = attrs_offset_in_tag + a.val_end;
        match local_name(a.key) {
            "w" => w_span = Some((abs_start, abs_end)),
            "h" => h_span = Some((abs_start, abs_end)),
            _ => {}
        }
    }

    let mut edits: Vec<(usize, usize, &str)> = Vec::new();
    if sec.page_w.is_finite()
        && sec.page_w > CRAFT_MAX_LEN_PT
        && let Some((s, e)) = w_span
    {
        edits.push((s, e, &w_val));
    }
    if sec.page_h.is_finite()
        && sec.page_h > CRAFT_MAX_LEN_PT
        && let Some((s, e)) = h_span
    {
        edits.push((s, e, &h_val));
    }
    edits.sort_by_key(|(s, _, _)| *s);

    let mut out = String::with_capacity(tag_text.len() + 16);
    let mut cursor = 0usize;
    for (s, e, rep) in edits {
        if let Some(chunk) = tag_text.get(cursor..s) {
            out.push_str(chunk);
        }
        out.push_str(rep);
        cursor = e;
    }

    let insert_at = (1usize + body.len()).min(tag_text.len());
    if let Some(chunk) = tag_text.get(cursor..insert_at) {
        out.push_str(chunk);
    }
    if sec.page_w.is_finite() && sec.page_w > CRAFT_MAX_LEN_PT && w_span.is_none() {
        out.push_str(" w:w=\"");
        out.push_str(&w_val);
        out.push('"');
    }
    if sec.page_h.is_finite() && sec.page_h > CRAFT_MAX_LEN_PT && h_span.is_none() {
        out.push_str(" w:h=\"");
        out.push_str(&h_val);
        out.push('"');
    }
    if let Some(tail) = tag_text.get(insert_at..) {
        out.push_str(tail);
    }
    out
}

fn decode_xml_bytes(bytes: &[u8]) -> Option<Cow<'_, str>> {
    match bytes.get(..2) {
        Some([0xFF, 0xFE]) => Some(Cow::Owned(decode_utf16(bytes.get(2..)?, true))),
        Some([0xFE, 0xFF]) => Some(Cow::Owned(decode_utf16(bytes.get(2..)?, false))),
        _ => {
            let s = std::str::from_utf8(bytes).ok()?;
            Some(Cow::Borrowed(s.strip_prefix('\u{FEFF}').unwrap_or(s)))
        }
    }
}

fn decode_utf16(bytes: &[u8], le: bool) -> String {
    let units = bytes.as_chunks::<2>().0.iter().map(|&c| if le { u16::from_le_bytes(c) } else { u16::from_be_bytes(c) });
    let s: String = char::decode_utf16(units).map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)).collect();
    if let Some(rest) = s.strip_prefix('\u{FEFF}') { rest.to_owned() } else { s }
}

fn next_tag(xml: &str, mut pos: usize) -> Option<(usize, usize, &str)> {
    while pos < xml.len() {
        let rel = xml.get(pos..)?.find('<')?;
        let lt = pos + rel;
        let rest = xml.get(lt..)?;
        if rest.starts_with("<!--") {
            let end = rest.find("-->")?;
            pos = lt + end + 3;
        } else if rest.starts_with("<?") {
            let end = rest.find("?>")?;
            pos = lt + end + 2;
        } else if rest.starts_with("<![CDATA[") {
            let end = rest.find("]]>")?;
            pos = lt + end + 3;
        } else if rest.starts_with("<!") {
            let end = find_tag_end(rest, 2)?;
            pos = lt + end + 1;
        } else {
            let end = find_tag_end(rest, 1)?;
            let inner = xml.get(lt + 1..lt + end)?;
            return Some((lt, lt + end + 1, inner));
        }
    }
    None
}

fn find_tag_end(s: &str, start: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut quote: Option<u8> = None;
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(i),
            None => {}
        }
        i += 1;
    }
    None
}

fn split_tag(inner: &str) -> (bool, bool, &str, &str) {
    let trimmed = inner.trim_end();
    if let Some(rest) = trimmed.strip_prefix('/') {
        let name = rest.split_whitespace().next().unwrap_or("");
        return (true, false, name, "");
    }
    let (is_empty, body) = match trimmed.strip_suffix('/') {
        Some(b) => (true, b),
        None => (false, inner),
    };
    let body_trim = body.trim_start();
    let name_end = body_trim.find(|c: char| c.is_ascii_whitespace()).unwrap_or(body_trim.len());
    let name = body_trim.get(..name_end).unwrap_or("");
    let attrs_part = body_trim.get(name_end..).unwrap_or("");
    (false, is_empty, name, attrs_part)
}

fn local_name(qname: &str) -> &str {
    qname.rsplit(':').next().unwrap_or(qname)
}

struct AttrSpan<'a> {
    key: &'a str,
    val: &'a str,
    val_start: usize,
    val_end: usize,
}

fn parse_attrs(attrs_part: &str) -> Vec<AttrSpan<'_>> {
    let mut out = Vec::new();
    let bytes = attrs_part.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && out.len() < 128 {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let key_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' {
            i += 1;
        }
        let key_end = i;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if bytes.get(i) != Some(&b'=') {
            break;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let Some(&q) = bytes.get(i).filter(|&&b| b == b'"' || b == b'\'') else {
            break;
        };
        i += 1;
        let val_start = i;
        while i < bytes.len() && bytes[i] != q {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let val_end = i;
        i += 1;
        if let (Some(key), Some(val)) = (attrs_part.get(key_start..key_end), attrs_part.get(val_start..val_end)) {
            out.push(AttrSpan { key, val, val_start, val_end });
        }
    }
    out
}

fn unescape_xml(s: &str) -> Cow<'_, str> {
    if !s.contains('&') {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';') {
            let entity = &after[..semi];
            let decoded = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => u32::from_str_radix(&entity[2..], 16).ok().and_then(char::from_u32),
                _ if entity.starts_with('#') => entity[1..].parse::<u32>().ok().and_then(char::from_u32),
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    Cow::Owned(out)
}

fn parse_page_measure(s: &str) -> Option<f32> {
    let t = s.trim();
    if t.is_empty() || t.len() > 40 {
        return None;
    }
    let bytes = t.as_bytes();
    let mut split = t.len();
    let mut in_exp = false;
    for (i, &b) in bytes.iter().enumerate() {
        if b.is_ascii_digit() || b == b'.' {
            in_exp = false;
            continue;
        }
        if (b == b'-' || b == b'+') && (i == 0 || in_exp) {
            in_exp = false;
            continue;
        }
        if b == b'e' || b == b'E' {
            let rest = bytes.get(i + 1..)?;
            let after_sign = match rest.first() {
                Some(&sig) if sig == b'+' || sig == b'-' => rest.get(1..)?,
                _ => rest,
            };
            if after_sign.first().is_some_and(u8::is_ascii_digit) {
                in_exp = true;
                continue;
            }
        }
        split = i;
        break;
    }
    let (num, unit) = t.split_at(split);
    let v: f64 = num.parse().ok()?;
    if !v.is_finite() {
        return None;
    }
    let unit_lower = unit.trim().to_ascii_lowercase();
    let pt = match unit_lower.as_str() {
        "" => v / 20.0,
        "pt" => v,
        "in" => v * 72.0,
        "cm" => v * 72.0 / 2.54,
        "mm" => v * 72.0 / 25.4,
        "pc" | "pi" => v * 12.0,
        "px" => v * 0.75,
        "emu" => v / 12_700.0,
        _ => return None,
    };
    let pt = pt as f32;
    (pt.is_finite() && pt >= MIN_DOCX_PAGE_SIDE).then_some(pt.clamp(MIN_DOCX_PAGE_SIDE, MAX_PAGE_SIDE))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wordcraft_doc::{CharProps, Paragraph, para_block};

    #[test]
    fn multi_section_and_flat_600cm_pages_roundtrip() {
        let cm = 72.0 / 2.54;
        let mut p1 = Paragraph::with_text("Section 1", CharProps::default());
        p1.section = Some(Box::new(SectionProps { page_w: cm * 600.0, page_h: cm * 20.0, landscape: true, ..Default::default() }));
        let mut d = Document::new();
        d.body = vec![para_block(p1), para_block(Paragraph::with_text("Section 2", CharProps::default()))];
        d.last_section.page_w = cm * 19.0;
        d.last_section.page_h = cm * 600.0;

        for bytes in [write(&d).unwrap(), write_as(&d, Flavor::Template).unwrap()] {
            let back = read(&bytes).unwrap();
            let secs = back.sections();
            assert_eq!(secs.len(), 2);
            assert!((secs[0].1.page_w - cm * 600.0).abs() < 0.5);
            assert!((secs[0].1.page_h - cm * 20.0).abs() < 0.5);
            assert!(secs[0].1.landscape);
            assert!((secs[1].1.page_w - cm * 19.0).abs() < 0.5);
            assert!((secs[1].1.page_h - cm * 600.0).abs() < 0.5);
        }

        let flat = write_flat(&d).unwrap();
        let back_flat = read_xml(&flat).unwrap();
        let secs = back_flat.sections();
        assert_eq!(secs.len(), 2);
        assert!((secs[0].1.page_w - cm * 600.0).abs() < 0.5);
        assert!((secs[1].1.page_h - cm * 600.0).abs() < 0.5);
    }

    #[test]
    fn hostile_and_measured_pg_sz_values_are_bounded() {
        assert_eq!(parse_page_measure("600cm").map(|v| (v - 600.0 * 72.0 / 2.54).abs() < 0.01), Some(true));
        assert_eq!(parse_page_measure("1e30pt"), Some(MAX_PAGE_SIDE));
        assert_eq!(parse_page_measure("10pt"), None);
        assert_eq!(parse_page_measure("-500"), None);

        let sec = SectionProps { page_w: 17_008.0, page_h: 17_008.0, ..Default::default() };
        assert_eq!(rewrite_pg_sz_tag(r#"<w:pgSz w:w="12240" w:h="15840"/>"#, &sec), r#"<w:pgSz w:w="340160" w:h="340160"/>"#);
        assert_eq!(rewrite_pg_sz_tag(r#"<w:pgSz w:w="12240" w:h="15840" />"#, &sec), r#"<w:pgSz w:w="340160" w:h="340160" />"#);
    }
}
