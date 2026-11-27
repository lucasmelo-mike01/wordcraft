//! OpenDocument Text (`.odt`, `.ott`, `.fodt`) import and export via `craft-odf`.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use wordcraft_doc::props::TextColor;
use wordcraft_doc::section::MAX_PAGE_SIDE;
use wordcraft_doc::styles::{HEADING_BLUE, REFERENCE_SANS_FONT, REFERENCE_SERIF_FONT};
use wordcraft_doc::{Block, Document, SectionProps};
use wordcraft_fonts::{FontDb, word::strip_instance_digits};

pub use craft_odf::text::{CryptError, TEMPLATE_MIME, TEXT_MIME, decrypt, encrypt, is_encrypted};

/// `craft-odf` caps `fo:page-width` / `fo:page-height` at 22" (1584 pt), below WordCraft's 600 cm limit.
const CRAFT_ODF_MAX_PAGE_SIDE: f32 = 1584.0;
const MIN_ODT_PAGE_SIDE: f32 = 36.0;
const MAX_ODT_ZIP_ENTRIES: u64 = 20_000;
const MAX_ODT_ZIP_BYTES: u64 = 256 << 20;
const MAX_ODT_XML_BYTES: u64 = 64 << 20;
const MAX_FONT_FACES: usize = 2_000;
const MAX_PAGE_LAYOUTS: usize = 5_000;
const MAX_FONT_NAME_LEN: usize = 256;

fn shared_section(page: &SectionProps) -> craft_wordmodel::SectionProps {
    let mut d = Document::new();
    d.last_section = page.clone();
    wordcraft_docx::to_shared_model(&d).map(|s| s.last_section).unwrap_or_default()
}

pub fn import(bytes: &[u8]) -> Result<Document, String> {
    let shared = craft_odf::text::import(bytes)?;
    let mut doc = wordcraft_docx::from_shared_model(shared).map_err(|e| e.to_string())?;
    finalize_import(&mut doc, OdtSource::Package(bytes));
    Ok(doc)
}

pub fn import_on(bytes: &[u8], page: &SectionProps) -> Result<Document, String> {
    let shared = craft_odf::text::import_on(bytes, &shared_section(page))?;
    let mut doc = wordcraft_docx::from_shared_model(shared).map_err(|e| e.to_string())?;
    finalize_import(&mut doc, OdtSource::Package(bytes));
    Ok(doc)
}

pub fn import_flat(bytes: &[u8]) -> Result<Document, String> {
    let shared = craft_odf::text::import_flat(bytes)?;
    let mut doc = wordcraft_docx::from_shared_model(shared).map_err(|e| e.to_string())?;
    finalize_import(&mut doc, OdtSource::Flat(bytes));
    Ok(doc)
}

pub fn import_flat_on(bytes: &[u8], page: &SectionProps) -> Result<Document, String> {
    let shared = craft_odf::text::import_flat_on(bytes, &shared_section(page))?;
    let mut doc = wordcraft_docx::from_shared_model(shared).map_err(|e| e.to_string())?;
    finalize_import(&mut doc, OdtSource::Flat(bytes));
    Ok(doc)
}

pub fn export(doc: &Document) -> Result<Vec<u8>, String> {
    let shared = wordcraft_docx::to_shared_model(doc).map_err(|e| e.to_string())?;
    craft_odf::text::export(&shared)
}

pub fn export_template(doc: &Document) -> Result<Vec<u8>, String> {
    let shared = wordcraft_docx::to_shared_model(doc).map_err(|e| e.to_string())?;
    craft_odf::text::export_template(&shared)
}

pub fn export_flat(doc: &Document) -> Result<Vec<u8>, String> {
    let shared = wordcraft_docx::to_shared_model(doc).map_err(|e| e.to_string())?;
    craft_odf::text::export_flat(&shared)
}

// ---------------------------------------------------------------------------
// Post-import adaptations over `craft-odf`
// ---------------------------------------------------------------------------

enum OdtSource<'a> {
    Package(&'a [u8]),
    Flat(&'a [u8]),
}

fn finalize_import(doc: &mut Document, source: OdtSource<'_>) {
    apply_heading_parity(doc);

    let need_pages = doc_has_clamped_odt_page(doc);
    let need_fonts = doc_has_digit_suffixed_font(doc);
    if !need_pages && !need_fonts {
        return;
    }

    let extracted = match source {
        OdtSource::Package(bytes) => extract_from_package(bytes, need_pages, need_fonts),
        OdtSource::Flat(bytes) => extract_from_flat(bytes, need_pages, need_fonts),
    };

    if need_pages {
        recover_page_sizes(doc, &extracted.pages);
    }
    if need_fonts {
        normalize_document_fonts(doc, &extracted.font_faces);
    }
}

fn apply_heading_parity(doc: &mut Document) {
    let styles = Arc::make_mut(&mut doc.styles);
    let blue = Some(TextColor::Rgb(HEADING_BLUE));
    for n in 1..=9u8 {
        let id = format!("Heading{n}");
        let Some(st) = styles.get_mut(&id) else { continue };
        if n <= 3 || st.chr.color == blue {
            st.chr.color = None;
        }
        if n <= 3 {
            if st.chr.bold.is_none() {
                st.chr.bold = Some(true);
            }
            if st.chr.font.is_none() {
                st.chr.font = Some(match n {
                    2 => REFERENCE_SANS_FONT.into(),
                    _ => REFERENCE_SERIF_FONT.into(),
                });
            }
        }
    }
    if let Some(title) = styles.get_mut("Title")
        && title.chr.color == blue
    {
        title.chr.color = None;
    }
}

fn doc_has_clamped_odt_page(doc: &Document) -> bool {
    let clamped = |s: &SectionProps| {
        (s.page_w.is_finite() && s.page_w >= CRAFT_ODF_MAX_PAGE_SIDE) || (s.page_h.is_finite() && s.page_h >= CRAFT_ODF_MAX_PAGE_SIDE)
    };
    doc.sections().iter().any(|(_, s)| clamped(s))
}

fn font_might_normalize(font: &str) -> bool {
    let Some(base) = strip_instance_digits(font) else { return false };
    !base.is_empty() && !FontDb::global().has_family(font)
}

fn blocks_have_digit_font(blocks: &[Arc<Block>]) -> bool {
    let mut stack: Vec<&Block> = blocks.iter().map(|b| &**b).collect();
    while let Some(b) = stack.pop() {
        match b {
            Block::Para(p) => {
                if p.mark.font.as_deref().is_some_and(font_might_normalize)
                    || p.props.drop_cap_font.as_deref().is_some_and(font_might_normalize)
                    || p.runs.iter().any(|r| r.props.font.as_deref().is_some_and(font_might_normalize))
                {
                    return true;
                }
            }
            Block::Table(t) => {
                for cell in t.rows.iter().flat_map(|r| r.cells.iter()) {
                    stack.extend(cell.blocks.iter().map(|cb| &**cb));
                }
            }
        }
    }
    false
}

fn doc_has_digit_suffixed_font(doc: &Document) -> bool {
    if doc.styles.default_chr.font.as_deref().is_some_and(font_might_normalize) {
        return true;
    }
    for st in &doc.styles.styles {
        if st.chr.font.as_deref().is_some_and(font_might_normalize) {
            return true;
        }
        if let Some(tbl) = &st.table {
            let tbl_fonts = [
                &tbl.header_chr.font,
                &tbl.band_chr.font,
                &tbl.first_col_chr.font,
                &tbl.last_col_chr.font,
                &tbl.total_chr.font,
                &tbl.col_band_chr.font,
            ];
            if tbl_fonts.into_iter().any(|f| f.as_deref().is_some_and(font_might_normalize))
                || tbl.regions.values().any(|r| r.chr.font.as_deref().is_some_and(font_might_normalize))
            {
                return true;
            }
        }
    }
    for abs in &doc.numbering.abstracts {
        if abs.levels.iter().any(|l| l.chr.font.as_deref().is_some_and(font_might_normalize)) {
            return true;
        }
    }
    for num in &doc.numbering.nums {
        if num.level_overrides.iter().any(|(_, l)| l.chr.font.as_deref().is_some_and(font_might_normalize)) {
            return true;
        }
    }
    if blocks_have_digit_font(&doc.body) {
        return true;
    }
    doc.parts.values().any(|part| blocks_have_digit_font(&part.blocks))
}

#[derive(Clone, Copy, Debug)]
struct OdtPageLayout {
    w: f32,
    h: f32,
    orient: Option<bool>,
}

#[derive(Default)]
struct ExtractedOdtInfo {
    pages: OdtPageMap,
    font_faces: Vec<String>,
}

#[derive(Default)]
struct OdtPageMap {
    layouts: HashMap<String, OdtPageLayout>,
    masters_order: Vec<String>,
    master_to_layout: HashMap<String, String>,
    style_to_master: HashMap<String, String>,
    body_masters: Vec<String>,
}

fn extract_from_package(bytes: &[u8], need_pages: bool, need_fonts: bool) -> ExtractedOdtInfo {
    let mut info = ExtractedOdtInfo::default();
    let limits = craft_zip::Limits { max_entries: MAX_ODT_ZIP_ENTRIES, max_total_bytes: MAX_ODT_ZIP_BYTES };
    let Ok(mut archive) = craft_zip::Archive::open(bytes, limits) else { return info };

    if let Ok(Some(styles_bytes)) = archive.read("styles.xml", MAX_ODT_XML_BYTES)
        && craft_xml::parse(&styles_bytes).is_ok()
        && let Some(styles_xml) = decode_xml_bytes(&styles_bytes)
    {
        if need_pages {
            scan_styles_pages(&styles_xml, &mut info.pages);
        }
        if need_fonts {
            scan_font_faces(&styles_xml, &mut info.font_faces);
        }
    }

    let need_content = need_fonts || (need_pages && info.pages.layouts.len() > 1);
    if need_content
        && let Ok(Some(content_bytes)) = archive.read("content.xml", MAX_ODT_XML_BYTES)
        && craft_xml::parse(&content_bytes).is_ok()
        && let Some(content_xml) = decode_xml_bytes(&content_bytes)
    {
        if need_pages {
            scan_content_masters(&content_xml, &mut info.pages);
        }
        if need_fonts {
            scan_font_faces(&content_xml, &mut info.font_faces);
        }
    }

    info
}

fn extract_from_flat(bytes: &[u8], need_pages: bool, need_fonts: bool) -> ExtractedOdtInfo {
    let mut info = ExtractedOdtInfo::default();
    if craft_xml::parse(bytes).is_err() {
        return info;
    }
    let Some(xml) = decode_xml_bytes(bytes) else { return info };
    if need_pages {
        scan_styles_pages(&xml, &mut info.pages);
        scan_content_masters(&xml, &mut info.pages);
    }
    if need_fonts {
        scan_font_faces(&xml, &mut info.font_faces);
    }
    info
}

fn scan_font_faces(xml: &str, out: &mut Vec<String>) {
    let mut pos = 0usize;
    while let Some((_, next_pos, inner)) = next_tag(xml, pos) {
        pos = next_pos;
        if out.len() >= MAX_FONT_FACES {
            break;
        }
        let (is_end, _, qname, attrs_part) = split_tag(inner);
        if is_end || local_name(qname) != "font-face" {
            continue;
        }
        for a in parse_attrs(attrs_part) {
            if local_name(a.key) == "font-family" {
                let raw = unescape_xml(a.val);
                let family = raw.split(',').next().unwrap_or("").trim().trim_matches(['\'', '"']);
                if !family.is_empty()
                    && family.chars().count() <= MAX_FONT_NAME_LEN
                    && !out.iter().any(|existing| existing.eq_ignore_ascii_case(family))
                {
                    out.push(family.to_string());
                }
            }
        }
    }
}

fn scan_styles_pages(xml: &str, pages: &mut OdtPageMap) {
    let mut cur_layout: Option<String> = None;
    let mut in_text = false;
    let mut pos = 0usize;
    while let Some((_, next_pos, inner)) = next_tag(xml, pos) {
        pos = next_pos;
        let (is_end, is_empty, qname, attrs_part) = split_tag(inner);
        let loc = local_name(qname);
        if is_end {
            match loc {
                "page-layout" => cur_layout = None,
                "text" => in_text = false,
                _ => {}
            }
            continue;
        }
        if loc == "text" && qname.starts_with("office:") && !is_empty {
            in_text = true;
            continue;
        }
        if in_text {
            continue;
        }
        match loc {
            "page-layout" if !is_empty && pages.layouts.len() < MAX_PAGE_LAYOUTS => {
                cur_layout = parse_attrs(attrs_part).into_iter().find(|a| local_name(a.key) == "name").map(|a| unescape_xml(a.val).into_owned());
            }
            "page-layout-properties" => {
                if let Some(name) = cur_layout.as_ref() {
                    let (mut w, mut h, mut orient) = (None, None, None);
                    for a in parse_attrs(attrs_part) {
                        match local_name(a.key) {
                            "page-width" => w = parse_odt_page_length(&unescape_xml(a.val)),
                            "page-height" => h = parse_odt_page_length(&unescape_xml(a.val)),
                            "print-orientation" => {
                                let v = a.val.trim();
                                if v.eq_ignore_ascii_case("landscape") {
                                    orient = Some(true);
                                } else if v.eq_ignore_ascii_case("portrait") {
                                    orient = Some(false);
                                }
                            }
                            _ => {}
                        }
                    }
                    if let (Some(w), Some(h)) = (w, h) {
                        pages.layouts.insert(name.clone(), OdtPageLayout { w, h, orient });
                    }
                }
            }
            "master-page" if pages.masters_order.len() < MAX_PAGE_LAYOUTS => {
                let (mut name, mut layout) = (None, None);
                for a in parse_attrs(attrs_part) {
                    match local_name(a.key) {
                        "name" => name = Some(unescape_xml(a.val).into_owned()),
                        "page-layout-name" => layout = Some(unescape_xml(a.val).into_owned()),
                        _ => {}
                    }
                }
                if let (Some(n), Some(l)) = (name, layout) {
                    if !pages.master_to_layout.contains_key(&n) {
                        pages.masters_order.push(n.clone());
                    }
                    pages.master_to_layout.insert(n, l);
                }
            }
            "style" => {
                let (mut name, mut master) = (None, None);
                for a in parse_attrs(attrs_part) {
                    match local_name(a.key) {
                        "name" => name = Some(unescape_xml(a.val).into_owned()),
                        "master-page-name" => master = Some(unescape_xml(a.val).into_owned()),
                        _ => {}
                    }
                }
                if let (Some(n), Some(m)) = (name, master)
                    && !m.is_empty()
                    && pages.style_to_master.len() < 100_000
                {
                    pages.style_to_master.insert(n, m);
                }
            }
            _ => {}
        }
    }
}

fn scan_content_masters(xml: &str, pages: &mut OdtPageMap) {
    let mut in_text = false;
    let mut saw_para = false;
    let mut pos = 0usize;
    while let Some((_, next_pos, inner)) = next_tag(xml, pos) {
        pos = next_pos;
        let (is_end, is_empty, qname, attrs_part) = split_tag(inner);
        let loc = local_name(qname);
        if is_end {
            if loc == "text" && qname.starts_with("office:") {
                in_text = false;
            }
            continue;
        }
        if loc == "text" && qname.starts_with("office:") && !is_empty {
            in_text = true;
            continue;
        }
        if !in_text && loc == "style" {
            let (mut name, mut master) = (None, None);
            for a in parse_attrs(attrs_part) {
                match local_name(a.key) {
                    "name" => name = Some(unescape_xml(a.val).into_owned()),
                    "master-page-name" => master = Some(unescape_xml(a.val).into_owned()),
                    _ => {}
                }
            }
            if let (Some(n), Some(m)) = (name, master)
                && !m.is_empty()
                && pages.style_to_master.len() < 100_000
            {
                pages.style_to_master.insert(n, m);
            }
        } else if in_text && matches!(loc, "p" | "h") && qname.starts_with("text:") {
            let master = parse_attrs(attrs_part)
                .into_iter()
                .find(|a| local_name(a.key) == "style-name")
                .and_then(|a| pages.style_to_master.get(unescape_xml(a.val).as_ref()))
                .cloned();
            if let Some(m) = master {
                if !saw_para {
                    pages.body_masters.clear();
                }
                pages.body_masters.push(m);
            } else if !saw_para && let Some(first) = pages.masters_order.first() {
                pages.body_masters.push(first.clone());
            }
            saw_para = true;
        }
    }
}

fn layout_for_section(pages: &OdtPageMap, sec_idx: usize, sec: &SectionProps) -> Option<OdtPageLayout> {
    let by_master = pages
        .body_masters
        .get(sec_idx)
        .or_else(|| (sec_idx == 0).then(|| pages.masters_order.first()).flatten())
        .and_then(|m| pages.master_to_layout.get(m))
        .and_then(|l| pages.layouts.get(l))
        .copied();
    if let Some(layout) = by_master
        && (layout.w > CRAFT_ODF_MAX_PAGE_SIDE || layout.h > CRAFT_ODF_MAX_PAGE_SIDE)
    {
        return Some(layout);
    }

    // Fallback when a section break came from a column section or when only one layout is oversized.
    let mut oversized =
        pages.layouts.values().copied().filter(|l| l.w > CRAFT_ODF_MAX_PAGE_SIDE || l.h > CRAFT_ODF_MAX_PAGE_SIDE).collect::<Vec<_>>();
    if let Some(matched) = oversized.iter().copied().find(|l| {
        let w_ok = if sec.page_w >= CRAFT_ODF_MAX_PAGE_SIDE { l.w >= CRAFT_ODF_MAX_PAGE_SIDE } else { (l.w - sec.page_w).abs() < 0.5 };
        let h_ok = if sec.page_h >= CRAFT_ODF_MAX_PAGE_SIDE { l.h >= CRAFT_ODF_MAX_PAGE_SIDE } else { (l.h - sec.page_h).abs() < 0.5 };
        w_ok && h_ok
    }) {
        return Some(matched);
    }
    if oversized.len() == 1 { oversized.pop() } else { None }
}

fn recover_page_sizes(doc: &mut Document, pages: &OdtPageMap) {
    if pages.layouts.is_empty() {
        return;
    }
    let apply = |sec: &mut SectionProps, layout: OdtPageLayout| {
        if sec.page_w >= CRAFT_ODF_MAX_PAGE_SIDE {
            sec.page_w = layout.w;
        }
        if sec.page_h >= CRAFT_ODF_MAX_PAGE_SIDE {
            sec.page_h = layout.h;
        }
        sec.landscape = layout.orient.unwrap_or(sec.page_w > sec.page_h);
    };

    let mut sec_idx = 0usize;
    for b in &mut doc.body {
        let is_sec = matches!(&**b, Block::Para(p) if p.section.is_some());
        if !is_sec {
            continue;
        }
        let needs = matches!(
            &**b,
            Block::Para(p) if p.section.as_deref().is_some_and(|s| s.page_w >= CRAFT_ODF_MAX_PAGE_SIDE || s.page_h >= CRAFT_ODF_MAX_PAGE_SIDE)
        );
        if needs
            && let Block::Para(p) = Arc::make_mut(b)
            && let Some(sec) = p.section.as_deref_mut()
            && let Some(layout) = layout_for_section(pages, sec_idx, sec)
        {
            apply(sec, layout);
        }
        sec_idx += 1;
    }

    if (doc.last_section.page_w >= CRAFT_ODF_MAX_PAGE_SIDE || doc.last_section.page_h >= CRAFT_ODF_MAX_PAGE_SIDE)
        && let Some(layout) = layout_for_section(pages, sec_idx, &doc.last_section)
    {
        apply(&mut doc.last_section, layout);
    }
}

fn normalized_font(name: &str, font_faces: &[String]) -> Option<String> {
    let base = strip_instance_digits(name)?;
    if FontDb::global().has_family(name) {
        return None;
    }
    let known = font_faces.iter().any(|f| f.eq_ignore_ascii_case(base))
        || base.eq_ignore_ascii_case("Google Sans")
        || base.eq_ignore_ascii_case("Liberation Sans")
        || base.eq_ignore_ascii_case("Liberation Serif")
        || FontDb::global().has_family(base);
    known.then(|| base.to_string())
}

fn normalize_font_opt(slot: &mut Option<String>, font_faces: &[String]) {
    if let Some(current) = slot.as_deref()
        && let Some(norm) = normalized_font(current, font_faces)
    {
        *slot = Some(norm);
    }
}

fn normalize_blocks_fonts(blocks: &mut [Arc<Block>], font_faces: &[String]) {
    if !blocks_have_digit_font(blocks) {
        return;
    }
    let mut todo: Vec<&mut Block> = blocks.iter_mut().map(Arc::make_mut).collect();
    while let Some(b) = todo.pop() {
        match b {
            Block::Para(p) => {
                normalize_font_opt(&mut p.mark.font, font_faces);
                normalize_font_opt(&mut p.props.drop_cap_font, font_faces);
                for run in &mut p.runs {
                    normalize_font_opt(&mut run.props.font, font_faces);
                }
            }
            Block::Table(t) => {
                for cell in t.rows.iter_mut().flat_map(|r| r.cells.iter_mut()) {
                    if blocks_have_digit_font(&cell.blocks) {
                        todo.extend(cell.blocks.iter_mut().map(Arc::make_mut));
                    }
                }
            }
        }
    }
}

fn normalize_document_fonts(doc: &mut Document, font_faces: &[String]) {
    let styles = Arc::make_mut(&mut doc.styles);
    normalize_font_opt(&mut styles.default_chr.font, font_faces);
    for st in &mut styles.styles {
        normalize_font_opt(&mut st.chr.font, font_faces);
        if let Some(tbl) = &mut st.table {
            normalize_font_opt(&mut tbl.header_chr.font, font_faces);
            normalize_font_opt(&mut tbl.band_chr.font, font_faces);
            normalize_font_opt(&mut tbl.first_col_chr.font, font_faces);
            normalize_font_opt(&mut tbl.last_col_chr.font, font_faces);
            normalize_font_opt(&mut tbl.total_chr.font, font_faces);
            normalize_font_opt(&mut tbl.col_band_chr.font, font_faces);
            for region in tbl.regions.values_mut() {
                normalize_font_opt(&mut region.chr.font, font_faces);
            }
        }
    }

    let numbering = Arc::make_mut(&mut doc.numbering);
    for abs in &mut numbering.abstracts {
        for lvl in &mut abs.levels {
            normalize_font_opt(&mut lvl.chr.font, font_faces);
        }
    }
    for num in &mut numbering.nums {
        for (_, lvl) in &mut num.level_overrides {
            normalize_font_opt(&mut lvl.chr.font, font_faces);
        }
    }

    normalize_blocks_fonts(&mut doc.body, font_faces);
    for part in doc.parts.values_mut() {
        normalize_blocks_fonts(&mut part.blocks, font_faces);
    }
}

fn parse_odt_page_length(v: &str) -> Option<f32> {
    let v = v.trim().to_ascii_lowercase();
    let num = |s: &str| s.trim().parse::<f32>().ok().filter(|x| x.is_finite());
    let pt = if let Some(n) = v.strip_suffix("pt") {
        num(n)
    } else if let Some(n) = v.strip_suffix("in") {
        num(n).map(|x| x * 72.0)
    } else if let Some(n) = v.strip_suffix("cm") {
        num(n).map(|x| x * 72.0 / 2.54)
    } else if let Some(n) = v.strip_suffix("mm") {
        num(n).map(|x| x * 72.0 / 25.4)
    } else if let Some(n) = v.strip_suffix("pc") {
        num(n).map(|x| x * 12.0)
    } else if let Some(n) = v.strip_suffix("px") {
        num(n).map(|x| x * 0.75)
    } else {
        num(&v)
    };
    pt.filter(|x| *x >= MIN_ODT_PAGE_SIDE).map(|x| x.min(MAX_PAGE_SIDE))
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

struct Attr<'a> {
    key: &'a str,
    val: &'a str,
}

fn parse_attrs(attrs_part: &str) -> Vec<Attr<'_>> {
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
            out.push(Attr { key, val });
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

#[cfg(test)]
mod tests {
    use craft_zip::{Compression, Writer};
    use wordcraft_doc::styles::{REFERENCE_SANS_FONT, REFERENCE_SERIF_FONT};
    use wordcraft_doc::{Document, Rgb};

    fn odt_package(xml: &str, styles: Option<&str>) -> Vec<u8> {
        let mut z = Writer::new();
        z.add("mimetype", b"application/vnd.oasis.opendocument.text", Compression::Stored).unwrap();
        z.add("content.xml", xml.as_bytes(), Compression::Deflated).unwrap();
        if let Some(s) = styles {
            z.add("styles.xml", s.as_bytes(), Compression::Deflated).unwrap();
        }
        z.finish().unwrap()
    }

    /// A 600 cm page (LibreOffice's custom size) survives ODT: `craft-odf` clamps pages to
    /// 22 inches (1584 pt), which would truncate the Writer document.
    #[test]
    fn a_six_hundred_centimetre_page_survives_odt() {
        let cm = 72.0 / 2.54;
        let mut d = Document::new();
        d.ensure_nonempty();
        d.last_section.page_w = cm * 19.0;
        d.last_section.page_h = cm * 600.0;
        let back = super::import(&super::export(&d).unwrap()).unwrap();
        assert!((back.last_section.page_h - cm * 600.0).abs() < 0.5, "{}", back.last_section.page_h);
        assert!((back.last_section.page_w - cm * 19.0).abs() < 0.5);

        let flat = super::export_flat(&d).unwrap();
        let back_flat = super::import_flat(&flat).unwrap();
        assert!((back_flat.last_section.page_h - cm * 600.0).abs() < 0.5, "{}", back_flat.last_section.page_h);
        assert!((back_flat.last_section.page_w - cm * 19.0).abs() < 0.5);
    }

    /// An ODT that names no language does not inherit the built-in sheet's en-US, so the app's
    /// proofing default (pt-BR on a Portuguese interface) applies instead of English.
    #[test]
    fn imported_odt_has_no_default_language_of_its_own() {
        let mut d = Document::new();
        std::sync::Arc::make_mut(&mut d.styles).default_chr.lang = None;
        d.ensure_nonempty();
        let back = super::import(&super::export(&d).unwrap()).unwrap();
        assert_eq!(back.styles.default_chr.lang, None, "the file names no language");
    }

    /// Heading 1–3 imported from an ODT with LibreOffice's default heading color (#0F4761)
    /// preserve the automatic text colour (None) and reference fonts/weights, so they render
    /// pure white on a dark page and black on a light page.
    #[test]
    fn headings_with_default_heading_blue_retain_automatic_color() {
        let xml = r##"<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
            xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"
            xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0"
            xmlns:fo="urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0">
            <office:body><office:text>
                <text:h text:outline-level="1">Heading One</text:h>
                <text:h text:outline-level="2">Heading Two</text:h>
            </office:text></office:body>
        </office:document-content>"##;
        let styles = r##"<office:document-styles xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
            xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0"
            xmlns:fo="urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0">
            <office:styles>
                <style:style style:name="Heading" style:family="paragraph">
                    <style:text-properties fo:color="#0f4761"/>
                </style:style>
                <style:style style:name="Heading_20_1" style:display-name="Heading 1" style:family="paragraph" style:parent-style-name="Heading">
                    <style:text-properties fo:font-size="20pt"/>
                </style:style>
                <style:style style:name="Heading_20_2" style:display-name="Heading 2" style:family="paragraph" style:parent-style-name="Heading">
                    <style:text-properties fo:font-size="16pt"/>
                </style:style>
            </office:styles>
        </office:document-styles>"##;
        let doc = super::import(&odt_package(xml, Some(styles))).unwrap();
        let h1 = doc.styles.get("Heading1").expect("Heading1 style");
        assert_eq!(h1.chr.color, None, "Heading 1 keeps automatic colour");
        assert_eq!(h1.chr.size, Some(20.0));
        assert_eq!(h1.chr.font.as_deref(), Some(REFERENCE_SERIF_FONT));
        assert_eq!(h1.chr.bold, Some(true));

        let h2 = doc.styles.get("Heading2").expect("Heading2 style");
        assert_eq!(h2.chr.color, None, "Heading 2 keeps automatic colour");
        assert_eq!(h2.chr.size, Some(16.0));
        assert_eq!(h2.chr.font.as_deref(), Some(REFERENCE_SANS_FONT));
        assert_eq!(h2.chr.bold, Some(true));
    }

    #[test]
    fn font_family_with_trailing_digits_is_normalized_to_base_font() {
        let xml = r##"<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
            xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"
            xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0"
            xmlns:fo="urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0">
            <office:automatic-styles>
                <style:style style:name="T1" style:family="text">
                    <style:text-properties fo:font-family="'Google Sans1'"/>
                </style:style>
            </office:automatic-styles>
            <office:body><office:text>
                <text:p><text:span text:style-name="T1">Test text</text:span></text:p>
            </office:text></office:body>
        </office:document-content>"##;
        let doc = super::import(&odt_package(xml, None)).unwrap();
        let p = doc.body.first().and_then(|b| b.as_para()).expect("para");
        let span = p.runs.first().expect("run");
        assert_eq!(span.props.font.as_deref(), Some("Google Sans"));
    }

    /// The page background (`fo:background-color` of the page layout) is a document setting, as in
    /// the DOCX reader: the reference Writer document has `#181818`, and WordCraft keeps it.
    #[test]
    fn a_page_background_survives_a_round_trip() {
        let mut d = Document::new();
        d.ensure_nonempty();
        d.settings.page_color = Some(Rgb(0x18, 0x18, 0x18));
        let bytes = super::export(&d).unwrap();
        let back = super::import(&bytes).unwrap();
        assert_eq!(back.settings.page_color, Some(Rgb(0x18, 0x18, 0x18)));

        let mut plain = Document::new();
        plain.ensure_nonempty();
        let plain = super::import(&super::export(&plain).unwrap()).unwrap();
        assert_eq!(plain.settings.page_color, None, "no background, none in the file");
    }
}
