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
    forms: Vec<String>,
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

        // Collect inflected Form redirects that are not already headwords.
        let mut redirects: BTreeMap<String, String> = BTreeMap::new();
        for entry in &entries {
            for form in &entry.forms {
                if !by_lemma.contains_key(form) && !redirects.contains_key(form) {
                    redirects.insert(form.clone(), entry.lemma.clone());
                }
            }
        }

        let total = (by_lemma.len() + redirects.len()) as u64;
        let mut progress_state = ProgressState::new("GwaXmlLoader::new", total, 10, prog_rpt);

        let mut payloads: Vec<Vec<u8>> = Vec::with_capacity(total as usize);
        let mut records: Vec<ZdbRecord> = Vec::with_capacity(total as usize);

        for (lemma, entry_indices) in &by_lemma {
            let bytes = render_headword_html(
                lemma,
                entry_indices,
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

        for (form, target) in &redirects {
            let clean_target = sanitize_headword(target);
            let bytes = format!("@@@LINK={}", clean_target).into_bytes();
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
    let mut current_sense: Option<RawSense> = None;
    let mut current_synset: Option<RawSynset> = None;

    let mut in_pronunciation = false;
    let mut current_pron_variety = String::new();
    let mut in_sense_example = false;
    let mut in_definition = false;
    let mut in_synset_example = false;
    let mut text_buf = String::new();

    let mut buf: Vec<u8> = Vec::with_capacity(4096);

    loop {
        buf.clear();
        match xml.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                handle_open_tag(
                    &e,
                    false,
                    &mut current_entry,
                    &mut current_sense,
                    &mut current_synset,
                    &mut synsets,
                    &mut in_pronunciation,
                    &mut current_pron_variety,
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
                    &mut current_sense,
                    &mut current_synset,
                    &mut synsets,
                    &mut in_pronunciation,
                    &mut current_pron_variety,
                    &mut in_sense_example,
                    &mut in_definition,
                    &mut in_synset_example,
                    &mut text_buf,
                )?;
            }
            Ok(Event::Text(e)) => {
                if in_pronunciation || in_sense_example || in_definition || in_synset_example {
                    text_buf.push_str(&e.xml_content(XmlVersion::Implicit1_0));
                }
            }
            Ok(Event::CData(e)) => {
                if in_pronunciation || in_sense_example || in_definition || in_synset_example {
                    text_buf.push_str(&e.xml_content(XmlVersion::Implicit1_0));
                }
            }
            Ok(Event::GeneralRef(e)) => {
                if in_pronunciation || in_sense_example || in_definition || in_synset_example {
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
                        if !pron.is_empty()
                            && let Some(entry) = current_entry.as_mut() {
                                entry.prons.push((std::mem::take(&mut current_pron_variety), pron));
                            }
                        in_pronunciation = false;
                        text_buf.clear();
                    }
                }
                "Example" => {
                    let ex = text_buf.trim().to_string();
                    if in_sense_example {
                        if !ex.is_empty()
                            && let Some(sense) = current_sense.as_mut() {
                                sense.examples.push(ex);
                            }
                        in_sense_example = false;
                        text_buf.clear();
                    } else if in_synset_example {
                        if !ex.is_empty()
                            && let Some(syn) = current_synset.as_mut() {
                                syn.examples.push(ex);
                            }
                        in_synset_example = false;
                        text_buf.clear();
                    }
                }
                "Definition" => {
                    if in_definition {
                        let def = text_buf.trim().to_string();
                        if !def.is_empty()
                            && let Some(syn) = current_synset.as_mut() {
                                syn.defs.push(def);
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
                    if let Some(entry) = current_entry.take()
                        && !entry.lemma.is_empty() {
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
                "Synset" => {
                    if let Some(syn) = current_synset.take()
                        && !syn.id.is_empty() {
                            synsets.insert(syn.id.clone(), syn);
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
    current_sense: &mut Option<RawSense>,
    current_synset: &mut Option<RawSynset>,
    synsets: &mut HashMap<String, RawSynset>,
    in_pronunciation: &mut bool,
    current_pron_variety: &mut String,
    in_sense_example: &mut bool,
    in_definition: &mut bool,
    in_synset_example: &mut bool,
    text_buf: &mut String,
) -> Result<()> {
    match e.local_name().as_ref() {
        "LexicalEntry" if !is_empty => {
            *current_entry = Some(RawEntry::default());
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
        "Form" => {
            if let Some(entry) = current_entry.as_mut()
                && let Some(wf) = attr_value(e, "writtenForm")? {
                    let trimmed = wf.trim();
                    if !trimmed.is_empty() {
                        entry.forms.push(trimmed.to_string());
                    }
                }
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
    let esc = escape_html(word);
    format!(r#"<a href="entry://{}">{}</a>"#, esc, esc)
}

fn render_headword_html(
    lemma: &str,
    entry_indices: &[usize],
    entries: &[RawEntry],
    synsets: &HashMap<String, RawSynset>,
    sense_to_lemma: &HashMap<String, String>,
    synset_to_lemmas: &HashMap<String, Vec<String>>,
) -> String {
    let mut out = String::with_capacity(512);
    out.push_str("<div><h3>");
    out.push_str(&escape_html(&sanitize_headword(lemma)));
    out.push_str("</h3>");

    for &idx in entry_indices {
        let entry = &entries[idx];
        out.push_str("<h4>");
        out.push_str(&escape_html(pos_label(&entry.pos)));
        if !entry.prons.is_empty() {
            out.push_str(r#" <span class="pron">"#);
            for (i, (variety, ipa)) in entry.prons.iter().enumerate() {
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
