use crate::syntax::malformed;
use docsight_core::{DocsightError, XmpMetadata};
use std::collections::BTreeMap;

const MAX_XMP_DEPTH: usize = 64;

const DC_NS: &str = "http://purl.org/dc/elements/1.1/";
const XMP_NS: &str = "http://ns.adobe.com/xap/1.0/";
const PDF_NS: &str = "http://ns.adobe.com/pdf/1.3/";
const RDF_NS: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const XML_NS: &str = "http://www.w3.org/XML/1998/namespace";

#[derive(Clone, Debug)]
struct ElementFrame {
    raw_name: String,
    namespace: Option<String>,
    local: String,
    lang: Option<String>,
    namespaces: BTreeMap<String, String>,
    text: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FieldTarget {
    Title,
    Creator,
    Description,
    Subject,
    CreatorTool,
    Producer,
    CreateDate,
    ModifyDate,
}

pub(crate) fn parse_xmp(bytes: &[u8]) -> Result<Option<XmpMetadata>, DocsightError> {
    let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let input = std::str::from_utf8(body)
        .map_err(|_| malformed("PDF XMP metadata stream is not valid UTF-8"))?;

    let mut parser = XmpParser {
        input,
        cursor: 0,
        stack: Vec::new(),
        metadata: XmpMetadata::default(),
        active_field: None,
        title_candidates: Vec::new(),
        description_candidates: Vec::new(),
    };
    parser.parse()?;

    if !parser.title_candidates.is_empty() {
        parser.metadata.title = select_lang_value(&parser.title_candidates);
    }
    if !parser.description_candidates.is_empty() {
        parser.metadata.description = select_lang_value(&parser.description_candidates);
    }

    if is_empty_metadata(&parser.metadata) {
        Ok(None)
    } else {
        Ok(Some(parser.metadata))
    }
}

fn is_empty_metadata(metadata: &XmpMetadata) -> bool {
    metadata.title.is_none()
        && metadata.creators.is_empty()
        && metadata.description.is_none()
        && metadata.creator_tool.is_none()
        && metadata.producer.is_none()
        && metadata.create_date.is_none()
        && metadata.modify_date.is_none()
        && metadata.subjects.is_empty()
}

fn select_lang_value(candidates: &[(Option<String>, String)]) -> Option<String> {
    if let Some((_, value)) = candidates
        .iter()
        .find(|(lang, value)| lang.as_deref() == Some("x-default") && !value.is_empty())
    {
        return Some(value.clone());
    }
    candidates
        .iter()
        .find(|(_, value)| !value.is_empty())
        .map(|(_, value)| value.clone())
}

struct XmpParser<'a> {
    input: &'a str,
    cursor: usize,
    stack: Vec<ElementFrame>,
    metadata: XmpMetadata,
    active_field: Option<(usize, FieldTarget, bool)>,
    title_candidates: Vec<(Option<String>, String)>,
    description_candidates: Vec<(Option<String>, String)>,
}

impl<'a> XmpParser<'a> {
    fn parse(&mut self) -> Result<(), DocsightError> {
        let mut saw_root = false;
        while self.cursor < self.input.len() {
            let rest = &self.input[self.cursor..];
            if let Some(next_lt) = rest.find('<') {
                let text = &rest[..next_lt];
                if self.stack.is_empty() {
                    if !text.chars().all(char::is_whitespace) {
                        return Err(malformed(
                            "unexpected text outside root element in XMP metadata",
                        ));
                    }
                } else {
                    let decoded = decode_entities(text)?;
                    self.append_text(&decoded);
                }
                self.cursor += next_lt;
                if self.remaining().starts_with("<!--") {
                    self.skip_comment()?;
                } else if self.remaining().starts_with("<![CDATA[") {
                    let cdata = self.read_cdata()?;
                    if self.stack.is_empty() {
                        if !cdata.chars().all(char::is_whitespace) {
                            return Err(malformed(
                                "unexpected CDATA outside root element in XMP metadata",
                            ));
                        }
                    } else {
                        self.append_text(cdata);
                    }
                } else if self.remaining().starts_with("<?") {
                    self.skip_processing_instruction()?;
                } else if self.remaining().starts_with("<!") {
                    return Err(malformed(
                        "disallowed XML declaration or DTD construct in XMP metadata",
                    ));
                } else if self.remaining().starts_with("</") {
                    self.parse_end_tag()?;
                } else {
                    if self.stack.is_empty() {
                        saw_root = true;
                    }
                    self.parse_start_tag()?;
                }
            } else {
                if self.stack.is_empty() {
                    if !rest.chars().all(char::is_whitespace) {
                        return Err(malformed(
                            "unexpected trailing text outside root element in XMP metadata",
                        ));
                    }
                } else {
                    let decoded = decode_entities(rest)?;
                    self.append_text(&decoded);
                }
                self.cursor = self.input.len();
            }
        }
        if !self.stack.is_empty() {
            return Err(malformed("unclosed XML element in XMP metadata"));
        }
        if !saw_root {
            return Err(malformed("XMP metadata stream contains no root element"));
        }
        Ok(())
    }

    fn remaining(&self) -> &'a str {
        &self.input[self.cursor..]
    }

    fn append_text(&mut self, text: &str) {
        if let Some(frame) = self.stack.last_mut() {
            frame.text.push_str(text);
        }
    }

    fn skip_comment(&mut self) -> Result<(), DocsightError> {
        self.cursor += 4;
        let end = self
            .remaining()
            .find("-->")
            .ok_or_else(|| malformed("unterminated XML comment in XMP metadata"))?;
        if self.remaining()[..end].contains("--") {
            return Err(malformed("invalid '--' inside XML comment in XMP metadata"));
        }
        self.cursor += end + 3;
        Ok(())
    }

    fn read_cdata(&mut self) -> Result<&'a str, DocsightError> {
        self.cursor += 9;
        let end = self
            .remaining()
            .find("]]>")
            .ok_or_else(|| malformed("unterminated CDATA section in XMP metadata"))?;
        let text = &self.remaining()[..end];
        self.cursor += end + 3;
        Ok(text)
    }

    fn skip_processing_instruction(&mut self) -> Result<(), DocsightError> {
        self.cursor += 2;
        let end = self
            .remaining()
            .find("?>")
            .ok_or_else(|| malformed("unterminated processing instruction in XMP metadata"))?;
        self.cursor += end + 2;
        Ok(())
    }

    fn parse_start_tag(&mut self) -> Result<(), DocsightError> {
        self.cursor += 1;
        let raw_name = self.read_name()?;
        if self.stack.len() >= MAX_XMP_DEPTH {
            return Err(DocsightError::ResourceLimit {
                resource: "PDF XMP XML depth".to_owned(),
                limit: MAX_XMP_DEPTH as u64,
            });
        }

        let mut raw_attrs = Vec::new();
        let mut self_closing = false;
        loop {
            self.skip_ws();
            if self.remaining().starts_with("/>") {
                self.cursor += 2;
                self_closing = true;
                break;
            }
            if self.remaining().starts_with('>') {
                self.cursor += 1;
                break;
            }
            let attr_name = self.read_name()?;
            self.skip_ws();
            if !self.remaining().starts_with('=') {
                return Err(malformed("expected '=' after XML attribute name in XMP"));
            }
            self.cursor += 1;
            self.skip_ws();
            let attr_value = self.read_attr_value()?;
            raw_attrs.push((attr_name, attr_value));
        }

        let mut namespaces = self
            .stack
            .last()
            .map(|frame| frame.namespaces.clone())
            .unwrap_or_default();
        let mut lang = None;
        let mut attrs = Vec::new();
        for (attr_name, attr_value) in raw_attrs {
            if attr_name == "xmlns" {
                namespaces.insert(String::new(), attr_value);
            } else if let Some(prefix) = attr_name.strip_prefix("xmlns:") {
                namespaces.insert(prefix.to_owned(), attr_value);
            } else {
                attrs.push((attr_name, attr_value));
            }
        }

        let (namespace, local) = resolve_qname(raw_name, &namespaces, true)?;
        let mut resolved_attrs = Vec::with_capacity(attrs.len());
        for (attr_name, attr_value) in attrs {
            let (attr_ns, attr_local) = resolve_qname(attr_name, &namespaces, false)?;
            if attr_ns.as_deref() == Some(XML_NS) && attr_local == "lang" {
                lang = Some(attr_value.trim().to_owned());
            }
            resolved_attrs.push((attr_ns, attr_local, attr_value));
        }

        if namespace.as_deref() == Some(RDF_NS) && local == "Description" {
            for (attr_ns, attr_local, attr_value) in &resolved_attrs {
                let value = attr_value.trim();
                if value.is_empty() {
                    continue;
                }
                match (attr_ns.as_deref(), *attr_local) {
                    (Some(DC_NS), "title") => {
                        self.title_candidates.push((None, value.to_owned()));
                    }
                    (Some(DC_NS), "description") => {
                        self.description_candidates.push((None, value.to_owned()));
                    }
                    (Some(XMP_NS), "CreatorTool") if self.metadata.creator_tool.is_none() => {
                        self.metadata.creator_tool = Some(value.to_owned());
                    }
                    (Some(PDF_NS), "Producer") if self.metadata.producer.is_none() => {
                        self.metadata.producer = Some(value.to_owned());
                    }
                    (Some(XMP_NS), "CreateDate") if self.metadata.create_date.is_none() => {
                        self.metadata.create_date = Some(value.to_owned());
                    }
                    (Some(XMP_NS), "ModifyDate") if self.metadata.modify_date.is_none() => {
                        self.metadata.modify_date = Some(value.to_owned());
                    }
                    _ => {}
                }
            }
        }

        let depth = self.stack.len();
        if self.active_field.is_none()
            && let Some(target) = field_target(namespace.as_deref(), local)
        {
            self.active_field = Some((depth, target, false));
        }

        let frame = ElementFrame {
            raw_name: raw_name.to_owned(),
            namespace,
            local: local.to_owned(),
            lang,
            namespaces,
            text: String::new(),
        };
        self.stack.push(frame);

        if self_closing {
            self.finish_current_element()?;
        }
        Ok(())
    }

    fn parse_end_tag(&mut self) -> Result<(), DocsightError> {
        self.cursor += 2;
        let raw_name = self.read_name()?;
        self.skip_ws();
        if !self.remaining().starts_with('>') {
            return Err(malformed("expected '>' closing XML end tag in XMP"));
        }
        self.cursor += 1;
        let Some(top) = self.stack.last() else {
            return Err(malformed("unexpected closing XML tag in XMP metadata"));
        };
        if top.raw_name != raw_name {
            return Err(malformed(format!(
                "mismatched closing XML tag </{raw_name}> for <{}> in XMP metadata",
                top.raw_name
            )));
        }
        self.finish_current_element()
    }

    fn finish_current_element(&mut self) -> Result<(), DocsightError> {
        let frame = self
            .stack
            .pop()
            .ok_or_else(|| malformed("unexpected XML closing tag in XMP metadata"))?;
        let depth = self.stack.len();
        let trimmed = frame.text.trim();
        if let Some((field_depth, target, saw_items)) = self.active_field {
            if frame.namespace.as_deref() == Some(RDF_NS)
                && frame.local == "li"
                && depth > field_depth
            {
                if !trimmed.is_empty() {
                    self.record_field(target, frame.lang.clone(), trimmed);
                }
                self.active_field = Some((field_depth, target, true));
            } else if depth == field_depth {
                if !saw_items && !trimmed.is_empty() {
                    self.record_field(target, frame.lang, trimmed);
                }
                self.active_field = None;
            }
        }
        Ok(())
    }

    fn record_field(&mut self, target: FieldTarget, lang: Option<String>, value: &str) {
        match target {
            FieldTarget::Title => self.title_candidates.push((lang, value.to_owned())),
            FieldTarget::Creator => self.metadata.creators.push(value.to_owned()),
            FieldTarget::Description => self.description_candidates.push((lang, value.to_owned())),
            FieldTarget::Subject => self.metadata.subjects.push(value.to_owned()),
            FieldTarget::CreatorTool => {
                if self.metadata.creator_tool.is_none() {
                    self.metadata.creator_tool = Some(value.to_owned());
                }
            }
            FieldTarget::Producer => {
                if self.metadata.producer.is_none() {
                    self.metadata.producer = Some(value.to_owned());
                }
            }
            FieldTarget::CreateDate => {
                if self.metadata.create_date.is_none() {
                    self.metadata.create_date = Some(value.to_owned());
                }
            }
            FieldTarget::ModifyDate => {
                if self.metadata.modify_date.is_none() {
                    self.metadata.modify_date = Some(value.to_owned());
                }
            }
        }
    }

    fn skip_ws(&mut self) {
        let rest = self.remaining();
        let trimmed = rest.trim_start_matches(|ch: char| ch.is_ascii_whitespace());
        self.cursor += rest.len() - trimmed.len();
    }

    fn read_name(&mut self) -> Result<&'a str, DocsightError> {
        let rest = self.remaining();
        let len = rest
            .char_indices()
            .take_while(|(idx, ch)| {
                if *idx == 0 {
                    ch.is_ascii_alphabetic() || *ch == '_' || *ch == ':' || !ch.is_ascii()
                } else {
                    ch.is_ascii_alphanumeric()
                        || matches!(*ch, '_' | '-' | '.' | ':')
                        || !ch.is_ascii()
                }
            })
            .last()
            .map(|(idx, ch)| idx + ch.len_utf8())
            .unwrap_or(0);
        if len == 0 {
            return Err(malformed("expected XML name in XMP metadata"));
        }
        let name = &rest[..len];
        self.cursor += len;
        Ok(name)
    }

    fn read_attr_value(&mut self) -> Result<String, DocsightError> {
        let quote = self
            .remaining()
            .chars()
            .next()
            .filter(|ch| *ch == '"' || *ch == '\'')
            .ok_or_else(|| malformed("expected quoted XML attribute value in XMP metadata"))?;
        self.cursor += quote.len_utf8();
        let end = self
            .remaining()
            .find(quote)
            .ok_or_else(|| malformed("unterminated XML attribute value in XMP metadata"))?;
        let raw = &self.remaining()[..end];
        if raw.contains('<') {
            return Err(malformed(
                "unexpected '<' inside XML attribute value in XMP metadata",
            ));
        }
        self.cursor += end + quote.len_utf8();
        decode_entities(raw)
    }
}

fn resolve_qname<'a>(
    raw: &'a str,
    namespaces: &BTreeMap<String, String>,
    use_default_ns: bool,
) -> Result<(Option<String>, &'a str), DocsightError> {
    if let Some((prefix, local)) = raw.split_once(':') {
        if local.is_empty() || prefix.is_empty() || local.contains(':') {
            return Err(malformed("invalid qualified XML name in XMP metadata"));
        }
        if prefix == "xml" {
            return Ok((Some(XML_NS.to_owned()), local));
        }
        let uri = namespaces
            .get(prefix)
            .ok_or_else(|| malformed(format!("unbound XML namespace prefix '{prefix}' in XMP")))?;
        Ok((Some(uri.clone()), local))
    } else if use_default_ns {
        Ok((namespaces.get("").cloned(), raw))
    } else {
        Ok((None, raw))
    }
}

fn field_target(namespace: Option<&str>, local: &str) -> Option<FieldTarget> {
    match (namespace, local) {
        (Some(DC_NS), "title") => Some(FieldTarget::Title),
        (Some(DC_NS), "creator") => Some(FieldTarget::Creator),
        (Some(DC_NS), "description") => Some(FieldTarget::Description),
        (Some(DC_NS), "subject") => Some(FieldTarget::Subject),
        (Some(XMP_NS), "CreatorTool") => Some(FieldTarget::CreatorTool),
        (Some(PDF_NS), "Producer") => Some(FieldTarget::Producer),
        (Some(XMP_NS), "CreateDate") => Some(FieldTarget::CreateDate),
        (Some(XMP_NS), "ModifyDate") => Some(FieldTarget::ModifyDate),
        _ => None,
    }
}

fn decode_entities(input: &str) -> Result<String, DocsightError> {
    if !input.contains('&') {
        return Ok(input.to_owned());
    }
    let mut output = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        output.push_str(&rest[..amp]);
        let after_amp = &rest[amp + 1..];
        let semi = after_amp
            .find(';')
            .ok_or_else(|| malformed("unterminated XML entity reference in XMP metadata"))?;
        let entity = &after_amp[..semi];
        match entity {
            "amp" => output.push('&'),
            "lt" => output.push('<'),
            "gt" => output.push('>'),
            "quot" => output.push('"'),
            "apos" => output.push('\''),
            _ if entity.starts_with("#x") => {
                let code = u32::from_str_radix(&entity[2..], 16)
                    .map_err(|_| malformed("invalid hex character reference in XMP metadata"))?;
                let ch = char::from_u32(code)
                    .filter(|ch| *ch != '\0')
                    .ok_or_else(|| malformed("invalid Unicode code point in XMP metadata"))?;
                output.push(ch);
            }
            _ if entity.starts_with('#') => {
                let code = entity[1..]
                    .parse::<u32>()
                    .map_err(|_| malformed("invalid decimal character reference in XMP"))?;
                let ch = char::from_u32(code)
                    .filter(|ch| *ch != '\0')
                    .ok_or_else(|| malformed("invalid Unicode code point in XMP metadata"))?;
                output.push(ch);
            }
            _ => {
                return Err(malformed(format!(
                    "disallowed XML entity reference '&{entity};' in XMP metadata"
                )));
            }
        }
        rest = &after_amp[semi + 1..];
    }
    output.push_str(rest);
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::parse_xmp;
    use docsight_core::DocsightError;

    #[test]
    fn parse_xmp_accepts_more_than_ten_thousand_elements() -> Result<(), DocsightError> {
        let mut xml = String::from(
            "<rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\" \
             xmlns:dc=\"http://purl.org/dc/elements/1.1/\"><rdf:Description><dc:subject><rdf:Bag>",
        );
        for index in 0..10_050_usize {
            xml.push_str(&format!("<rdf:li>item-{index}</rdf:li>"));
        }
        xml.push_str("</rdf:Bag></dc:subject></rdf:Description></rdf:RDF>");
        let parsed = parse_xmp(xml.as_bytes())?
            .ok_or_else(|| crate::syntax::malformed("expected XMP metadata"))?;
        assert_eq!(parsed.subjects.len(), 10_050);
        Ok(())
    }
}
