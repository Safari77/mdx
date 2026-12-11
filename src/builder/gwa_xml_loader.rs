//! Data loader for Global WordNet Association (GWA) WN-LMF XML files.
//!
//! Supports both uncompressed `.xml` and gzip-compressed `.xml.gz` files,
//! including WN-LMF 1.5 (Open English WordNet 2026).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use flate2::read::MultiGzDecoder;
use quick_xml::escape::resolve_xml_entity;
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};

use crate::builder::data_loader::{DataLoader, ZdbRecord};
use crate::utils::progress_report::{ProgressReportFn, ProgressState};
use crate::{Result, ZdbError};

#[derive(Default)]
struct RawForm {
    written_form: String,
    prons: Vec<(String, String)>,
    tags: Vec<String>,
}

#[derive(Default)]
struct RawSense {
    id: String,
    synset: String,
    examples: Vec<String>,
    rels: Vec<(String, String)>,
}

#[derive(Default)]
struct RawEntry {
    lemma: String,
    pos: String,
    prons: Vec<(String, String)>,
    forms: Vec<RawForm>,
    senses: Vec<RawSense>,
}

#[derive(Default)]
struct RawSynset {
    id: String,
    lexfile: String,
    defs: Vec<String>,
    examples: Vec<String>,
    rels: Vec<(String, String)>,
}

struct FormOrigin {
    lemma: String,
    pos: String,
    prons: Vec<(String, String)>,
    tags: Vec<String>,
}

/// Loader that parses a GWA WN-LMF XML (`.xml` or `.xml.gz`) dictionary
/// and serves rendered HTML entries to `ZDBBuilder`.
pub struct GwaXmlLoader {
    payloads: Vec<Vec<u8>>,
}

impl GwaXmlLoader {
    /// Parse a GWA WN-LMF XML file and produce the loader plus entry records.
    pub fn new(
        input_path: &str,
        prog_rpt: Option<ProgressReportFn>,
    ) -> Result<(Self, Vec<ZdbRecord>)> {
        let reader = open_xml_reader(Path::new(input_path))?;
        let (entries, synsets, sense_to_lemma, synset_to_lemmas) = parse_gwa_xml(reader)?;

        // Group lexical entries by headword lemma.
        let mut by_lemma: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (idx, entry) in entries.iter().enumerate() {
            by_lemma.entry(entry.lemma.clone()).or_default().push(idx);
        }

        // Collect all inflected/variant Form origins keyed by writtenForm,
        // merging homograph entries that share the same (lemma, pos).
        let mut form_origins: BTreeMap<String, Vec<FormOrigin>> = BTreeMap::new();
        for entry in &entries {
            for form in &entry.forms {
                if form.written_form == entry.lemma {
                    continue;
                }
                let origins = form_origins.entry(form.written_form.clone()).or_default();
                if let Some(existing) =
                    origins.iter_mut().find(|o| o.lemma == entry.lemma && o.pos == entry.pos)
                {
                    for pron in &form.prons {
                        if !existing.prons.contains(pron) {
                            existing.prons.push(pron.clone());
                        }
                    }
                    for tag in &form.tags {
                        if !existing.tags.contains(tag) {
                            existing.tags.push(tag.clone());
                        }
                    }
                } else {
                    origins.push(FormOrigin {
                        lemma: entry.lemma.clone(),
                        pos: entry.pos.clone(),
                        prons: form.prons.clone(),
                        tags: form.tags.clone(),
                    });
                }
            }
        }

        let standalone_form_count =
            form_origins.keys().filter(|form| !by_lemma.contains_key(*form)).count();
        let total = (by_lemma.len() + standalone_form_count) as u64;
        let mut progress_state = ProgressState::new("GwaXmlLoader::new", total, 10, prog_rpt);

        let mut payloads: Vec<Vec<u8>> = Vec::with_capacity(total as usize);
        let mut records: Vec<ZdbRecord> = Vec::with_capacity(total as usize);

        for (lemma, entry_indices) in &by_lemma {
            let extra_origins: Vec<&FormOrigin> = form_origins
                .get(lemma)
                .map(|list| list.iter().filter(|o| o.lemma != *lemma).collect())
                .unwrap_or_default();

            let bytes = render_headword_html(
                lemma,
                entry_indices,
                &extra_origins,
                &entries,
                &synsets,
                &sense_to_lemma,
                &synset_to_lemmas,
            )
            .into_bytes();
            let payload_idx = payloads.len() as u64;
            let content_len = bytes.len() as u64;
            payloads.push(bytes);
            records.push(make_record(lemma, payload_idx, content_len));

            if progress_state.report(payloads.len() as u64) {
                return Err(ZdbError::user_interrupted());
            }
        }

        for (form, origins) in &form_origins {
            if by_lemma.contains_key(form) {
                continue;
            }
            let origin_refs: Vec<&FormOrigin> = origins.iter().collect();
            let bytes = render_form_only_html(form, &origin_refs).into_bytes();
            let payload_idx = payloads.len() as u64;
            let content_len = bytes.len() as u64;
            payloads.push(bytes);
            records.push(make_record(form, payload_idx, content_len));

            if progress_state.report(payloads.len() as u64) {
                return Err(ZdbError::user_interrupted());
            }
        }

        Ok((Self { payloads }, records))
    }
}

impl DataLoader for GwaXmlLoader {
    fn load_data(&mut self, entry: &ZdbRecord) -> Result<Vec<u8>> {
        let idx = entry.position as usize;
        self.payloads.get(idx).cloned().ok_or_else(|| {
            ZdbError::invalid_parameter(format!("GWA XML payload index out of range: {}", idx))
        })
    }
}

/// Construct a `ZdbRecord` carrying our payload index in `position`.
fn make_record(key: &str, payload_idx: u64, content_len: u64) -> ZdbRecord {
    ZdbRecord {
        key: sanitize_headword(key),
        content_offset_in_source: 0, // Will be set later during building
        position: payload_idx,
        content: String::new(),
        content_len,
        line_no: 0,
    }
}

fn sanitize_headword(s: &str) -> String {
    s.replace(['\r', '\n'], " ")
}

fn push_or_merge_raw_form(forms: &mut Vec<RawForm>, incoming: RawForm) {
    if let Some(existing) = forms.iter_mut().find(|f| f.written_form == incoming.written_form) {
        for pron in incoming.prons {
            if !existing.prons.contains(&pron) {
                existing.prons.push(pron);
            }
        }
        for tag in incoming.tags {
            if !existing.tags.contains(&tag) {
                existing.tags.push(tag);
            }
        }
    } else {
        forms.push(incoming);
    }
}

/// Normalize optional `<Tag category="...">` values inside `<Form>`.
/// Maps inflectional Penn Treebank tags to readable labels and omits base-POS tags.
fn format_form_tag(category: &str, raw_tag: &str) -> Option<String> {
    if category.eq_ignore_ascii_case("penn") {
        return match raw_tag {
            "JJR" | "RBR" => Some("comparative".to_string()),
            "JJS" | "RBS" => Some("superlative".to_string()),
            "NNS" | "NNPS" => Some("plural".to_string()),
            "VBD" => Some("past".to_string()),
            "VBG" => Some("present participle".to_string()),
            "VBN" => Some("past participle".to_string()),
            "VBZ" => Some("3rd-person singular".to_string()),
            "VBP" => Some("present".to_string()),
            "NN" | "NNP" | "VB" | "JJ" | "RB" => None,
            other => Some(other.to_string()),
        };
    }
    Some(raw_tag.to_string())
}

fn open_xml_reader(path: &Path) -> Result<Box<dyn BufRead>> {
    let mut file = File::open(path)?;
    let mut magic = [0u8; 2];
    let is_gzip = match file.read_exact(&mut magic) {
        Ok(()) => magic == [0x1f, 0x8b],
        Err(_) => false,
    };
    file.seek(SeekFrom::Start(0))?;

    if is_gzip {
        Ok(Box::new(BufReader::new(MultiGzDecoder::new(file))))
    } else {
        Ok(Box::new(BufReader::new(file)))
    }
}

fn attr_value(tag: &BytesStart<'_>, name: &str) -> Result<Option<String>> {
    for attr in tag.attributes() {
        let attr = attr.map_err(|e| ZdbError::invalid_data_format(e.to_string()))?;
        if attr.key.local_name().as_ref() == name {
            let val = attr
                .normalized_value(XmlVersion::Implicit1_0)
                .map_err(|e| ZdbError::invalid_data_format(e.to_string()))?;
            return Ok(Some(val.into_owned()));
        }
    }
    Ok(None)
}

#[allow(clippy::type_complexity)]
fn parse_gwa_xml(
    reader: Box<dyn BufRead>,
) -> Result<(
    Vec<RawEntry>,
    HashMap<String, RawSynset>,
    HashMap<String, String>,
    HashMap<String, Vec<String>>,
)> {
    let mut xml = Reader::from_reader(reader);
    xml.config_mut().trim_text(false);

    let mut entries: Vec<RawEntry> = Vec::new();
    let mut synsets: HashMap<String, RawSynset> = HashMap::new();
    let mut sense_to_lemma: HashMap<String, String> = HashMap::new();
    let mut synset_to_lemmas: HashMap<String, Vec<String>> = HashMap::new();

    let mut current_entry: Option<RawEntry> = None;
    let mut current_form: Option<RawForm> = None;
    let mut current_sense: Option<RawSense> = None;
    let mut current_synset: Option<RawSynset> = None;

    let mut in_pronunciation = false;
    let mut current_pron_variety = String::new();
    let mut in_form_tag = false;
    let mut current_tag_category = String::new();
    let mut in_sense_example = false;
    let mut in_definition = false;
    let mut in_synset_example = false;
    let mut text_buf = String::new();

    let mut buf: Vec<u8> = Vec::with_capacity(4096);

    loop {
        buf.clear();
        let is_capturing = in_pronunciation
            || in_form_tag
            || in_sense_example
            || in_definition
            || in_synset_example;

        match xml.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                handle_open_tag(
                    &e,
                    false,
                    &mut current_entry,
                    &mut current_form,
                    &mut current_sense,
                    &mut current_synset,
                    &mut synsets,
                    &mut in_pronunciation,
                    &mut current_pron_variety,
                    &mut in_form_tag,
                    &mut current_tag_category,
                    &mut in_sense_example,
                    &mut in_definition,
                    &mut in_synset_example,
                    &mut text_buf,
                )?;
            }
            Ok(Event::Empty(e)) => {
                handle_open_tag(
                    &e,
                    true,
                    &mut current_entry,
                    &mut current_form,
                    &mut current_sense,
                    &mut current_synset,
                    &mut synsets,
                    &mut in_pronunciation,
                    &mut current_pron_variety,
                    &mut in_form_tag,
                    &mut current_tag_category,
                    &mut in_sense_example,
                    &mut in_definition,
                    &mut in_synset_example,
                    &mut text_buf,
                )?;
            }
            Ok(Event::Text(e)) => {
                if is_capturing {
                    text_buf.push_str(&e.xml_content(XmlVersion::Implicit1_0));
                }
            }
            Ok(Event::CData(e)) => {
                if is_capturing {
                    text_buf.push_str(&e.xml_content(XmlVersion::Implicit1_0));
                }
            }
            Ok(Event::GeneralRef(e)) => {
                if is_capturing {
                    if let Some(ch) = e
                        .resolve_char_ref()
                        .map_err(|err| ZdbError::invalid_data_format(err.to_string()))?
                    {
                        text_buf.push(ch);
                    } else if let Some(resolved) = resolve_xml_entity(&e) {
                        text_buf.push_str(resolved);
                    } else {
                        text_buf.push('&');
                        text_buf.push_str(&e);
                        text_buf.push(';');
                    }
                }
            }
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                "Pronunciation" => {
                    if in_pronunciation {
                        let pron = text_buf.trim().to_string();
                        let variety = std::mem::take(&mut current_pron_variety);
                        if !pron.is_empty() {
                            if let Some(form) = current_form.as_mut() {
                                form.prons.push((variety, pron));
                            } else if let Some(entry) = current_entry.as_mut() {
                                entry.prons.push((variety, pron));
                            }
                        }
                        in_pronunciation = false;
                        text_buf.clear();
                    }
                }
                "Tag" => {
                    if in_form_tag {
                        let raw_tag = text_buf.trim();
                        if !raw_tag.is_empty() {
                            if let Some(label) = format_form_tag(&current_tag_category, raw_tag) {
                                if let Some(form) = current_form.as_mut() {
                                    if !form.tags.contains(&label) {
                                        form.tags.push(label);
                                    }
                                }
                            }
                        }
                        current_tag_category.clear();
                        in_form_tag = false;
                        text_buf.clear();
                    }
                }
                "Form" => {
                    if let (Some(entry), Some(form)) = (current_entry.as_mut(), current_form.take())
                    {
                        if !form.written_form.is_empty() {
                            push_or_merge_raw_form(&mut entry.forms, form);
                        }
                    }
                    in_form_tag = false;
                }
                "Example" => {
                    let ex = text_buf.trim().to_string();
                    if in_sense_example {
                        if !ex.is_empty() {
                            if let Some(sense) = current_sense.as_mut() {
                                sense.examples.push(ex);
                            }
                        }
                        in_sense_example = false;
                        text_buf.clear();
                    } else if in_synset_example {
                        if !ex.is_empty() {
                            if let Some(syn) = current_synset.as_mut() {
                                syn.examples.push(ex);
                            }
                        }
                        in_synset_example = false;
                        text_buf.clear();
                    }
                }
                "Definition" => {
                    if in_definition {
                        let def = text_buf.trim().to_string();
                        if !def.is_empty() {
                            if let Some(syn) = current_synset.as_mut() {
                                syn.defs.push(def);
                            }
                        }
                        in_definition = false;
                        text_buf.clear();
                    }
                }
                "Sense" => {
                    if let (Some(entry), Some(sense)) =
                        (current_entry.as_mut(), current_sense.take())
                    {
                        entry.senses.push(sense);
                    }
                }
                "LexicalEntry" => {
                    current_form = None;
                    in_form_tag = false;
                    if let Some(entry) = current_entry.take() {
                        if !entry.lemma.is_empty() {
                            for sense in &entry.senses {
                                if !sense.id.is_empty() {
                                    sense_to_lemma.insert(sense.id.clone(), entry.lemma.clone());
                                }
                                if !sense.synset.is_empty() {
                                    let list =
                                        synset_to_lemmas.entry(sense.synset.clone()).or_default();
                                    if !list.contains(&entry.lemma) {
                                        list.push(entry.lemma.clone());
                                    }
                                }
                            }
                            entries.push(entry);
                        }
                    }
                }
                "Synset" => {
                    if let Some(syn) = current_synset.take() {
                        if !syn.id.is_empty() {
                            synsets.insert(syn.id.clone(), syn);
                        }
                    }
                }
                _ => {}
            },
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(ZdbError::invalid_data_format(format!(
                    "GWA XML parse error at byte {}: {}",
                    xml.error_position(),
                    e
                )));
            }
            _ => {}
        }
    }

    Ok((entries, synsets, sense_to_lemma, synset_to_lemmas))
}

#[allow(clippy::too_many_arguments)]
fn handle_open_tag(
    e: &BytesStart<'_>,
    is_empty: bool,
    current_entry: &mut Option<RawEntry>,
    current_form: &mut Option<RawForm>,
    current_sense: &mut Option<RawSense>,
    current_synset: &mut Option<RawSynset>,
    synsets: &mut HashMap<String, RawSynset>,
    in_pronunciation: &mut bool,
    current_pron_variety: &mut String,
    in_form_tag: &mut bool,
    current_tag_category: &mut String,
    in_sense_example: &mut bool,
    in_definition: &mut bool,
    in_synset_example: &mut bool,
    text_buf: &mut String,
) -> Result<()> {
    match e.local_name().as_ref() {
        "LexicalEntry" if !is_empty => {
            *current_entry = Some(RawEntry::default());
            *current_form = None;
        }
        "Lemma" => {
            if let Some(entry) = current_entry.as_mut() {
                if let Some(wf) = attr_value(e, "writtenForm")? {
                    entry.lemma = wf.trim().to_string();
                }
                if let Some(pos) = attr_value(e, "partOfSpeech")? {
                    entry.pos = pos;
                }
            }
        }
        "Pronunciation" if !is_empty && current_entry.is_some() => {
            *in_pronunciation = true;
            *current_pron_variety = attr_value(e, "variety")?.unwrap_or_default();
            text_buf.clear();
        }
        "Form" if current_entry.is_some() => {
            let wf =
                attr_value(e, "writtenForm")?.map(|s| s.trim().to_string()).unwrap_or_default();
            let form = RawForm { written_form: wf, prons: Vec::new(), tags: Vec::new() };
            if is_empty {
                if !form.written_form.is_empty() {
                    if let Some(entry) = current_entry.as_mut() {
                        push_or_merge_raw_form(&mut entry.forms, form);
                    }
                }
            } else {
                *current_form = Some(form);
            }
        }
        "Tag" if !is_empty && current_form.is_some() => {
            *in_form_tag = true;
            *current_tag_category = attr_value(e, "category")?.unwrap_or_default();
            text_buf.clear();
        }
        "Sense" if current_entry.is_some() => {
            let sense = RawSense {
                id: attr_value(e, "id")?.unwrap_or_default(),
                synset: attr_value(e, "synset")?.unwrap_or_default(),
                examples: Vec::new(),
                rels: Vec::new(),
            };
            if is_empty {
                if let Some(entry) = current_entry.as_mut() {
                    entry.senses.push(sense);
                }
            } else {
                *current_sense = Some(sense);
            }
        }
        "SenseRelation" => {
            if let Some(sense) = current_sense.as_mut() {
                let rtype = attr_value(e, "relType")?.unwrap_or_default();
                let target = attr_value(e, "target")?.unwrap_or_default();
                if !rtype.is_empty() && !target.is_empty() {
                    sense.rels.push((rtype, target));
                }
            }
        }
        "Synset" => {
            let syn = RawSynset {
                id: attr_value(e, "id")?.unwrap_or_default(),
                lexfile: attr_value(e, "lexfile")?.unwrap_or_default(),
                defs: Vec::new(),
                examples: Vec::new(),
                rels: Vec::new(),
            };
            if is_empty {
                if !syn.id.is_empty() {
                    synsets.insert(syn.id.clone(), syn);
                }
            } else {
                *current_synset = Some(syn);
            }
        }
        "Definition" if !is_empty && current_synset.is_some() => {
            *in_definition = true;
            text_buf.clear();
        }
        "Example" if !is_empty => {
            if current_sense.is_some() {
                *in_sense_example = true;
                text_buf.clear();
            } else if current_synset.is_some() {
                *in_synset_example = true;
                text_buf.clear();
            }
        }
        "SynsetRelation" => {
            if let Some(syn) = current_synset.as_mut() {
                let rtype = attr_value(e, "relType")?.unwrap_or_default();
                let target = attr_value(e, "target")?.unwrap_or_default();
                if !rtype.is_empty() && !target.is_empty() {
                    syn.rels.push((rtype, target));
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn pos_label(pos: &str) -> &str {
    match pos {
        "n" => "noun",
        "v" => "verb",
        "a" => "adjective",
        "s" => "adjective (satellite)",
        "r" => "adverb",
        "e" => "proper noun",
        other => other,
    }
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn make_entry_link(word: &str) -> String {
    let clean = sanitize_headword(word);
    let esc = escape_html(&clean);
    format!(r#"<a href="entry://{}">{}</a>"#, esc, esc)
}

fn append_prons_html(out: &mut String, prons: &[(String, String)], leading_space: bool) {
    if prons.is_empty() {
        return;
    }
    if leading_space {
        out.push(' ');
    }
    out.push_str(r#"<span class="pron">"#);
    for (i, (variety, ipa)) in prons.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        if !variety.is_empty() {
            out.push_str(&escape_html(variety));
            out.push(' ');
        }
        out.push('/');
        out.push_str(&escape_html(ipa));
        out.push('/');
    }
    out.push_str("</span>");
}

fn append_form_origins_note(out: &mut String, origins: &[&FormOrigin], is_also: bool) {
    if origins.is_empty() {
        return;
    }
    out.push_str("<p>");
    for (i, origin) in origins.iter().enumerate() {
        if !is_also && !origin.prons.is_empty() {
            if i > 0 {
                out.push_str(r#"<span class="wordDetail">; </span>"#);
            }
            append_prons_html(out, &origin.prons, false);
            out.push(' ');
            out.push_str(r#"<span class="wordDetail">"#);
        } else {
            out.push_str(r#"<span class="wordDetail">"#);
            if i == 0 {
                if is_also {
                    out.push_str("Also ");
                }
            } else {
                out.push_str("; ");
            }
        }

        out.push_str(&escape_html(pos_label(&origin.pos)));
        out.push_str(" form");
        if !origin.tags.is_empty() {
            out.push_str(" (");
            for (ti, tag) in origin.tags.iter().enumerate() {
                if ti > 0 {
                    out.push_str(", ");
                }
                out.push_str(&escape_html(tag));
            }
            out.push(')');
        }
        out.push_str(" of</span> ");
        out.push_str(&make_entry_link(&origin.lemma));
    }
    out.push_str("</p>");
}

fn render_form_only_html(form: &str, origins: &[&FormOrigin]) -> String {
    let mut out = String::with_capacity(192);
    out.push_str("<div><h3>");
    out.push_str(&escape_html(&sanitize_headword(form)));
    out.push_str("</h3>");
    append_form_origins_note(&mut out, origins, false);
    out.push_str("</div>");
    out
}

#[allow(clippy::too_many_arguments)]
fn render_headword_html(
    lemma: &str,
    entry_indices: &[usize],
    extra_origins: &[&FormOrigin],
    entries: &[RawEntry],
    synsets: &HashMap<String, RawSynset>,
    sense_to_lemma: &HashMap<String, String>,
    synset_to_lemmas: &HashMap<String, Vec<String>>,
) -> String {
    let mut out = String::with_capacity(512);
    out.push_str("<div><h3>");
    out.push_str(&escape_html(&sanitize_headword(lemma)));
    out.push_str("</h3>");

    append_form_origins_note(&mut out, extra_origins, true);

    for &idx in entry_indices {
        let entry = &entries[idx];
        out.push_str("<h4>");
        out.push_str(&escape_html(pos_label(&entry.pos)));
        append_prons_html(&mut out, &entry.prons, true);

        let distinct_forms: Vec<&RawForm> =
            entry.forms.iter().filter(|f| f.written_form != lemma).collect();
        if !distinct_forms.is_empty() {
            out.push_str(r#" <span class="wordDetail">(forms: "#);
            for (i, form) in distinct_forms.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&escape_html(&sanitize_headword(&form.written_form)));
                if !form.tags.is_empty() {
                    out.push_str(" [");
                    for (ti, tag) in form.tags.iter().enumerate() {
                        if ti > 0 {
                            out.push_str(", ");
                        }
                        out.push_str(&escape_html(tag));
                    }
                    out.push(']');
                }
            }
            out.push_str(")</span>");
        }
        out.push_str("</h4><ol>");

        for sense in &entry.senses {
            let syn = synsets.get(&sense.synset);
            out.push_str("<li>");
            if let Some(s) = syn {
                if !s.lexfile.is_empty() {
                    out.push('[');
                    out.push_str(&escape_html(&s.lexfile));
                    out.push_str("] ");
                }
                for (i, def) in s.defs.iter().enumerate() {
                    if i > 0 {
                        out.push_str("; ");
                    }
                    out.push_str(&escape_html(def));
                }
            }

            let syn_examples = syn.map(|s| s.examples.as_slice()).unwrap_or(&[]);
            if !syn_examples.is_empty() || !sense.examples.is_empty() {
                out.push_str("<br><i>");
                for (i, ex) in syn_examples.iter().chain(&sense.examples).enumerate() {
                    if i > 0 {
                        out.push_str("; ");
                    }
                    out.push('"');
                    out.push_str(&escape_html(ex));
                    out.push('"');
                }
                out.push_str("</i>");
            }

            if let Some(members) = synset_to_lemmas.get(&sense.synset) {
                let mut first = true;
                for w in members {
                    if w == lemma {
                        continue;
                    }
                    if first {
                        out.push_str("<br><b>Synonyms:</b> ");
                        first = false;
                    } else {
                        out.push_str(", ");
                    }
                    out.push_str(&make_entry_link(w));
                }
            }

            // Merge synset and sense relations; resolves both synset-targeted (e.g. 2026 exemplifies)
            // and sense-targeted links cleanly.
            let mut rel_order: Vec<&str> = Vec::new();
            let mut rel_words: HashMap<&str, Vec<&str>> = HashMap::new();
            let mut rel_seen: HashMap<&str, HashSet<&str>> = HashMap::new();

            let syn_rels = syn.map(|s| s.rels.as_slice()).unwrap_or(&[]);
            for (rtype, target) in syn_rels.iter().chain(&sense.rels) {
                let targets: &[String] = if let Some(words) = synset_to_lemmas.get(target) {
                    words.as_slice()
                } else if let Some(w) = sense_to_lemma.get(target) {
                    std::slice::from_ref(w)
                } else {
                    continue;
                };

                for w in targets {
                    if w == lemma {
                        continue;
                    }
                    let seen = rel_seen.entry(rtype.as_str()).or_default();
                    if seen.insert(w.as_str()) {
                        let list = rel_words.entry(rtype.as_str()).or_insert_with(|| {
                            rel_order.push(rtype.as_str());
                            Vec::new()
                        });
                        if list.len() < 8 {
                            list.push(w.as_str());
                        }
                    }
                }
            }

            for rtype in rel_order {
                if let Some(words) = rel_words.get(rtype) {
                    out.push_str("<br><b>");
                    out.push_str(&escape_html(&rtype.replace('_', " ")));
                    out.push_str(":</b> ");
                    for (i, w) in words.iter().enumerate() {
                        if i > 0 {
                            out.push_str(", ");
                        }
                        out.push_str(&make_entry_link(w));
                    }
                }
            }

            out.push_str("</li>");
        }

        out.push_str("</ol>");
    }

    out.push_str("</div>");
    out
}
