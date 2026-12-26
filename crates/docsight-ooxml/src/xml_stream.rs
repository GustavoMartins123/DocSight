use docsight_core::DocsightError;
use std::borrow::Cow;

pub const MAX_XML_DEPTH: usize = 64;
pub const MAX_XML_TOKEN_BYTES: usize = 1024 * 1024;

const XML_NS: &str = "http://www.w3.org/XML/1998/namespace";
const XMLNS_NS: &str = "http://www.w3.org/2000/xmlns/";

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct QName<'a> {
    pub namespace: Option<Cow<'a, str>>,
    pub local: &'a str,
    pub raw: &'a str,
}

impl<'a> QName<'a> {
    pub(crate) fn has_name(&self, namespace: &str, local: &str) -> bool {
        self.local == local && self.namespace.as_deref() == Some(namespace)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct XmlAttr<'a> {
    pub name: QName<'a>,
    pub value: Cow<'a, str>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StartElement<'a> {
    pub name: QName<'a>,
    pub attrs: Vec<XmlAttr<'a>>,
    pub start: usize,
}

impl<'a> StartElement<'a> {
    pub(crate) fn has_name(&self, namespace: &str, local: &str) -> bool {
        self.name.has_name(namespace, local)
    }

    pub(crate) fn attr(&self, namespace: &str, local: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|attr| attr.name.has_name(namespace, local))
            .map(|attr| attr.value.as_ref())
    }

    pub(crate) fn attr_local(&self, local: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|attr| attr.name.namespace.is_none() && attr.name.local == local)
            .map(|attr| attr.value.as_ref())
    }

    pub(crate) fn attr_ns_or_local(&self, namespace: &str, local: &str) -> Option<&str> {
        self.attr(namespace, local)
            .or_else(|| self.attr_local(local))
    }

    pub(crate) fn attr_any_local(&self, local: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|attr| attr.name.local == local)
            .map(|attr| attr.value.as_ref())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum XmlEvent<'a> {
    Start(StartElement<'a>),
    Empty(StartElement<'a>),
    End { name: QName<'a>, start: usize },
    Text(Cow<'a, str>),
    Eof,
}

struct OpenTag<'a> {
    raw: &'a str,
    ns_frame_len: usize,
}

struct RawAttr<'a> {
    raw_name: &'a str,
    value: Cow<'a, str>,
}

pub(crate) struct XmlReader<'a> {
    input: &'a str,
    bytes: &'a [u8],
    cursor: usize,
    saw_root: bool,
    root_closed: bool,
    at_prolog_start: bool,
    open_tags: Vec<OpenTag<'a>>,
    ns_stack: Vec<(&'a str, Option<Cow<'a, str>>)>,
}

impl<'a> XmlReader<'a> {
    pub(crate) fn new(input: &'a str) -> Self {
        let start = if input.starts_with('\u{feff}') {
            '\u{feff}'.len_utf8()
        } else {
            0
        };
        Self {
            input,
            bytes: input.as_bytes(),
            cursor: start,
            saw_root: false,
            root_closed: false,
            at_prolog_start: true,
            open_tags: Vec::new(),
            ns_stack: Vec::new(),
        }
    }

    pub(crate) fn next_event(&mut self) -> Result<XmlEvent<'a>, DocsightError> {
        self.read_next(true)
    }

    fn read_next(&mut self, emit_data: bool) -> Result<XmlEvent<'a>, DocsightError> {
        loop {
            if self.cursor >= self.bytes.len() {
                if !self.open_tags.is_empty() {
                    return Err(malformed("unclosed XML element"));
                }
                if !self.saw_root {
                    return Err(malformed("empty XML document"));
                }
                return Ok(XmlEvent::Eof);
            }

            if self.bytes[self.cursor] != b'<' {
                let start = self.cursor;
                let end = self.bytes[start..]
                    .iter()
                    .position(|byte| *byte == b'<')
                    .map_or(self.bytes.len(), |offset| start + offset);
                validate_xml_token_length(end.saturating_sub(start))?;
                let raw = self.slice(start, end)?;
                self.cursor = end;
                self.at_prolog_start = false;
                if self.open_tags.is_empty() {
                    if !raw.bytes().all(is_xml_whitespace) {
                        return Err(malformed("unexpected text outside the root XML element"));
                    }
                    continue;
                }
                if raw.contains("]]>") {
                    return Err(malformed("invalid ']]>' sequence in character data"));
                }
                let decoded = decode_text(raw, emit_data)?;
                if emit_data {
                    return Ok(XmlEvent::Text(decoded));
                }
                continue;
            }

            let start = self.cursor;
            let marker = self
                .bytes
                .get(start.checked_add(1).ok_or_else(xml_token_limit)?)
                .copied()
                .ok_or_else(|| malformed("unterminated XML markup"))?;

            if marker == b'!' {
                if self.bytes[start..].starts_with(b"<!--") {
                    let body_start = start.checked_add(4).ok_or_else(xml_token_limit)?;
                    let end = find_xml_sequence(self.bytes, body_start, b"-->")?;
                    validate_xml_token_length(end.saturating_sub(start))?;
                    let body = self.slice(body_start, end - 3)?;
                    if body.contains("--") {
                        return Err(malformed("comment must not contain '--'"));
                    }
                    validate_xml_chars(body)?;
                    self.cursor = end;
                    self.at_prolog_start = false;
                    continue;
                }
                if self.bytes[start..].starts_with(b"<![CDATA[") {
                    if self.open_tags.is_empty() {
                        return Err(malformed("CDATA section outside the root XML element"));
                    }
                    let body_start = start.checked_add(9).ok_or_else(xml_token_limit)?;
                    let end = find_xml_sequence(self.bytes, body_start, b"]]>")?;
                    validate_xml_token_length(end.saturating_sub(start))?;
                    let body = self.slice(body_start, end - 3)?;
                    validate_xml_chars(body)?;
                    self.cursor = end;
                    self.at_prolog_start = false;
                    if emit_data {
                        let normalized = normalize_line_endings(body);
                        validate_xml_token_length(normalized.len())?;
                        return Ok(XmlEvent::Text(normalized));
                    }
                    continue;
                }
                return Err(DocsightError::MalformedDocument {
                    message: "invalid OOXML: DTD or entity declarations are forbidden".to_owned(),
                });
            }

            if marker == b'?' {
                let body_start = start.checked_add(2).ok_or_else(xml_token_limit)?;
                let end = find_xml_sequence(self.bytes, body_start, b"?>")?;
                validate_xml_token_length(end.saturating_sub(start))?;
                let body = self.slice(body_start, end - 2)?;
                let target_len = body
                    .bytes()
                    .position(is_xml_whitespace)
                    .unwrap_or(body.len());
                let target = &body[..target_len];
                if target.is_empty() || !is_valid_name(target) {
                    return Err(malformed("invalid processing instruction target"));
                }
                if target.eq_ignore_ascii_case("xml") && !self.at_prolog_start {
                    return Err(malformed(
                        "XML declaration is only allowed at the document start",
                    ));
                }
                validate_xml_chars(body)?;
                self.cursor = end;
                self.at_prolog_start = false;
                continue;
            }

            self.at_prolog_start = false;
            if marker == b'/' {
                return self.parse_end_tag(start);
            }
            return self.parse_start_or_empty_tag(start, emit_data);
        }
    }

    fn parse_end_tag(&mut self, start: usize) -> Result<XmlEvent<'a>, DocsightError> {
        let mut cursor = start.checked_add(2).ok_or_else(xml_token_limit)?;
        let raw = self.read_name(&mut cursor)?;
        self.skip_ws(&mut cursor);
        if self.bytes.get(cursor).copied() != Some(b'>') {
            return Err(malformed("unterminated closing XML tag"));
        }
        let end = cursor.checked_add(1).ok_or_else(xml_token_limit)?;
        validate_xml_token_length(end.saturating_sub(start))?;
        let Some(open) = self.open_tags.pop() else {
            return Err(malformed("closing tag has no open element"));
        };
        if open.raw != raw {
            return Err(malformed(&format!(
                "mismatched closing tag </{raw}> for <{}>",
                open.raw
            )));
        }
        let name = self.resolve_element_name(raw)?;
        self.ns_stack.truncate(open.ns_frame_len);
        if self.open_tags.is_empty() {
            self.root_closed = true;
        }
        self.cursor = end;
        Ok(XmlEvent::End { name, start })
    }

    fn parse_start_or_empty_tag(
        &mut self,
        start: usize,
        emit_data: bool,
    ) -> Result<XmlEvent<'a>, DocsightError> {
        if self.open_tags.is_empty() && self.root_closed {
            return Err(malformed("multiple root XML elements are forbidden"));
        }
        let mut cursor = start.checked_add(1).ok_or_else(xml_token_limit)?;
        let raw_name = self.read_name(&mut cursor)?;
        validate_qname_syntax(raw_name)?;
        let mut raw_attrs = Vec::new();
        let mut self_closing = false;

        loop {
            let ws_start = cursor;
            self.skip_ws(&mut cursor);
            let had_ws = cursor > ws_start;
            let byte = self
                .bytes
                .get(cursor)
                .copied()
                .ok_or_else(|| malformed("unterminated XML tag"))?;
            if byte == b'>' {
                break;
            }
            if byte == b'/' {
                let close = cursor.checked_add(1).ok_or_else(xml_token_limit)?;
                if self.bytes.get(close).copied() != Some(b'>') {
                    return Err(malformed("malformed self-closing XML tag"));
                }
                cursor = close;
                self_closing = true;
                break;
            }
            if !had_ws {
                return Err(malformed("missing whitespace before XML attribute"));
            }
            let attr_name = self.read_name(&mut cursor)?;
            validate_qname_syntax(attr_name)?;
            validate_xml_token_length(attr_name.len())?;
            self.skip_ws(&mut cursor);
            if self.bytes.get(cursor).copied() != Some(b'=') {
                return Err(malformed("missing '=' after XML attribute name"));
            }
            cursor = cursor.checked_add(1).ok_or_else(xml_token_limit)?;
            self.skip_ws(&mut cursor);
            let quote = self
                .bytes
                .get(cursor)
                .copied()
                .filter(|b| *b == b'"' || *b == b'\'')
                .ok_or_else(|| malformed("XML attribute value must be quoted"))?;
            cursor = cursor.checked_add(1).ok_or_else(xml_token_limit)?;
            let val_start = cursor;
            while let Some(current) = self.bytes.get(cursor).copied() {
                if current == quote {
                    break;
                }
                if current == b'<' {
                    return Err(malformed("XML attribute value must not contain '<'"));
                }
                cursor = cursor.checked_add(1).ok_or_else(xml_token_limit)?;
            }
            if self.bytes.get(cursor).copied() != Some(quote) {
                return Err(malformed("unterminated XML attribute value"));
            }
            let raw_val = self.slice(val_start, cursor)?;
            validate_xml_token_length(raw_val.len())?;
            let is_ns_decl = attr_name == "xmlns" || attr_name.starts_with("xmlns:");
            let decoded_val = decode_attr_value(raw_val, emit_data || is_ns_decl)?;
            raw_attrs.push(RawAttr {
                raw_name: attr_name,
                value: decoded_val,
            });
            cursor = cursor.checked_add(1).ok_or_else(xml_token_limit)?;
        }

        let end = cursor.checked_add(1).ok_or_else(xml_token_limit)?;
        validate_xml_token_length(end.saturating_sub(start))?;
        let ns_frame_len = self.ns_stack.len();
        let mut declared_prefixes: Vec<&'a str> = Vec::new();
        for attr in &raw_attrs {
            if attr.raw_name == "xmlns" {
                if declared_prefixes.contains(&"") {
                    return Err(malformed("duplicate default namespace declaration"));
                }
                declared_prefixes.push("");
                if attr.value.as_ref() == XMLNS_NS || attr.value.as_ref() == XML_NS {
                    return Err(malformed("default namespace cannot use a reserved URI"));
                }
                let binding = (!attr.value.is_empty()).then(|| attr.value.clone());
                self.ns_stack.push(("", binding));
            } else if let Some(prefix) = attr.raw_name.strip_prefix("xmlns:") {
                if declared_prefixes.contains(&prefix) {
                    return Err(malformed(&format!(
                        "duplicate namespace declaration for prefix '{prefix}'"
                    )));
                }
                declared_prefixes.push(prefix);
                if attr.value.is_empty() {
                    return Err(malformed(&format!(
                        "namespace prefix '{prefix}' cannot be unbound"
                    )));
                }
                if prefix == "xmlns" {
                    return Err(malformed("prefix 'xmlns' cannot be declared"));
                }
                if prefix == "xml" && attr.value.as_ref() != XML_NS {
                    return Err(malformed("prefix 'xml' must bind to the XML namespace"));
                }
                if prefix != "xml"
                    && (attr.value.as_ref() == XML_NS || attr.value.as_ref() == XMLNS_NS)
                {
                    return Err(malformed("reserved namespace URI cannot be rebound"));
                }
                self.ns_stack.push((prefix, Some(attr.value.clone())));
            }
        }

        let elem_name = self.resolve_element_name(raw_name)?;
        let mut attrs = if emit_data {
            Vec::with_capacity(raw_attrs.len())
        } else {
            Vec::new()
        };
        let mut seen_attrs: Vec<(Option<Cow<'a, str>>, &'a str)> =
            Vec::with_capacity(raw_attrs.len());
        for attr in raw_attrs {
            if attr.raw_name == "xmlns" || attr.raw_name.starts_with("xmlns:") {
                continue;
            }
            let attr_qname = self.resolve_attr_name(attr.raw_name)?;
            if seen_attrs
                .iter()
                .any(|(ns, local)| *local == attr_qname.local && *ns == attr_qname.namespace)
            {
                return Err(malformed(&format!(
                    "duplicate XML attribute '{}'",
                    attr.raw_name
                )));
            }
            seen_attrs.push((attr_qname.namespace.clone(), attr_qname.local));
            if emit_data {
                attrs.push(XmlAttr {
                    name: attr_qname,
                    value: attr.value,
                });
            }
        }

        let next_depth = self
            .open_tags
            .len()
            .checked_add(1)
            .ok_or_else(xml_depth_limit)?;
        if next_depth > MAX_XML_DEPTH {
            return Err(xml_depth_limit());
        }
        self.cursor = end;
        if self.open_tags.is_empty() {
            self.saw_root = true;
        }
        if self_closing {
            self.ns_stack.truncate(ns_frame_len);
            if self.open_tags.is_empty() {
                self.root_closed = true;
            }
            return Ok(XmlEvent::Empty(StartElement {
                name: elem_name,
                attrs,
                start,
            }));
        }
        self.open_tags.push(OpenTag {
            raw: raw_name,
            ns_frame_len,
        });
        Ok(XmlEvent::Start(StartElement {
            name: elem_name,
            attrs,
            start,
        }))
    }

    fn resolve_element_name(&self, raw: &'a str) -> Result<QName<'a>, DocsightError> {
        if let Some((prefix, local)) = raw.split_once(':') {
            let namespace = self.lookup_prefix(prefix)?;
            Ok(QName {
                namespace,
                local,
                raw,
            })
        } else {
            let namespace = self
                .ns_stack
                .iter()
                .rev()
                .find(|(prefix, _)| prefix.is_empty())
                .and_then(|(_, uri)| uri.clone());
            Ok(QName {
                namespace,
                local: raw,
                raw,
            })
        }
    }

    fn resolve_attr_name(&self, raw: &'a str) -> Result<QName<'a>, DocsightError> {
        if let Some((prefix, local)) = raw.split_once(':') {
            let namespace = self.lookup_prefix(prefix)?;
            Ok(QName {
                namespace,
                local,
                raw,
            })
        } else {
            Ok(QName {
                namespace: None,
                local: raw,
                raw,
            })
        }
    }

    fn lookup_prefix(&self, prefix: &str) -> Result<Option<Cow<'a, str>>, DocsightError> {
        if prefix == "xml" {
            return Ok(Some(Cow::Borrowed(XML_NS)));
        }
        if prefix == "xmlns" {
            return Ok(Some(Cow::Borrowed(XMLNS_NS)));
        }
        self.ns_stack
            .iter()
            .rev()
            .find(|(bound, _)| *bound == prefix)
            .map(|(_, uri)| uri.clone())
            .ok_or_else(|| malformed(&format!("unbound XML namespace prefix '{prefix}'")))
    }

    fn read_name(&self, cursor: &mut usize) -> Result<&'a str, DocsightError> {
        let start = *cursor;
        let rest = self
            .input
            .get(start..)
            .ok_or_else(|| malformed("invalid UTF-8 boundary in XML name"))?;
        let mut chars = rest.char_indices();
        let Some((_, first)) = chars.next() else {
            return Err(malformed("expected XML name"));
        };
        if !is_name_start_char(first) {
            return Err(malformed("invalid XML name start character"));
        }
        let mut end_rel = first.len_utf8();
        for (offset, ch) in chars {
            if is_name_char(ch) {
                end_rel = offset + ch.len_utf8();
            } else {
                break;
            }
        }
        let end = start.checked_add(end_rel).ok_or_else(xml_token_limit)?;
        *cursor = end;
        self.slice(start, end)
    }

    fn skip_ws(&self, cursor: &mut usize) {
        while self
            .bytes
            .get(*cursor)
            .copied()
            .is_some_and(is_xml_whitespace)
        {
            *cursor = cursor.saturating_add(1);
        }
    }

    fn slice(&self, start: usize, end: usize) -> Result<&'a str, DocsightError> {
        self.input
            .get(start..end)
            .ok_or_else(|| malformed("invalid UTF-8 boundary in XML stream"))
    }
}

pub(crate) fn validate_xml(xml: &str) -> Result<(), DocsightError> {
    let mut reader = XmlReader::new(xml);
    loop {
        if matches!(reader.read_next(false)?, XmlEvent::Eof) {
            return Ok(());
        }
    }
}

fn find_xml_sequence(
    bytes: &[u8],
    mut cursor: usize,
    sequence: &[u8],
) -> Result<usize, DocsightError> {
    while cursor <= bytes.len().saturating_sub(sequence.len()) {
        if bytes[cursor..].starts_with(sequence) {
            return cursor
                .checked_add(sequence.len())
                .ok_or_else(xml_token_limit);
        }
        cursor = cursor.checked_add(1).ok_or_else(xml_token_limit)?;
    }
    Err(malformed("unterminated XML declaration"))
}

fn decode_text<'a>(raw: &'a str, emit_data: bool) -> Result<Cow<'a, str>, DocsightError> {
    if !raw.bytes().any(|b| b == b'&' || b == b'\r') {
        validate_xml_chars(raw)?;
        return Ok(Cow::Borrowed(raw));
    }
    if !emit_data {
        let mut decoded_len = 0_usize;
        decode_into(raw, false, &mut None, &mut decoded_len)?;
        validate_xml_token_length(decoded_len)?;
        return Ok(Cow::Borrowed(""));
    }
    let mut out = Some(String::with_capacity(raw.len()));
    let mut decoded_len = 0_usize;
    decode_into(raw, false, &mut out, &mut decoded_len)?;
    validate_xml_token_length(decoded_len)?;
    Ok(Cow::Owned(out.unwrap_or_default()))
}

fn decode_attr_value<'a>(raw: &'a str, emit_data: bool) -> Result<Cow<'a, str>, DocsightError> {
    if !raw
        .bytes()
        .any(|b| b == b'&' || b == b'\r' || b == b'\n' || b == b'\t')
    {
        validate_xml_chars(raw)?;
        return Ok(Cow::Borrowed(raw));
    }
    if !emit_data {
        let mut decoded_len = 0_usize;
        decode_into(raw, true, &mut None, &mut decoded_len)?;
        validate_xml_token_length(decoded_len)?;
        return Ok(Cow::Borrowed(""));
    }
    let mut out = Some(String::with_capacity(raw.len()));
    let mut decoded_len = 0_usize;
    decode_into(raw, true, &mut out, &mut decoded_len)?;
    validate_xml_token_length(decoded_len)?;
    Ok(Cow::Owned(out.unwrap_or_default()))
}

fn decode_into(
    raw: &str,
    normalize_attr_ws: bool,
    out: &mut Option<String>,
    decoded_len: &mut usize,
) -> Result<(), DocsightError> {
    let bytes = raw.as_bytes();
    let mut cursor = 0_usize;
    while cursor < bytes.len() {
        let byte = bytes[cursor];
        if byte == b'&' {
            let rel_semi = bytes[cursor + 1..]
                .iter()
                .position(|b| *b == b';')
                .ok_or_else(|| malformed("unterminated XML entity reference"))?;
            let entity = &raw[cursor + 1..cursor + 1 + rel_semi];
            let ch = decode_entity(entity)?;
            let ch_len = ch.len_utf8();
            *decoded_len = decoded_len
                .checked_add(ch_len)
                .ok_or_else(xml_token_limit)?;
            validate_xml_token_length(*decoded_len)?;
            if let Some(buffer) = out {
                buffer.push(ch);
            }
            cursor = cursor
                .checked_add(rel_semi + 2)
                .ok_or_else(xml_token_limit)?;
            continue;
        }
        if byte == b'\r' {
            let next_is_lf = bytes.get(cursor + 1).copied() == Some(b'\n');
            let ch = if normalize_attr_ws { ' ' } else { '\n' };
            *decoded_len = decoded_len.checked_add(1).ok_or_else(xml_token_limit)?;
            validate_xml_token_length(*decoded_len)?;
            if let Some(buffer) = out {
                buffer.push(ch);
            }
            cursor = cursor
                .checked_add(if next_is_lf { 2 } else { 1 })
                .ok_or_else(xml_token_limit)?;
            continue;
        }
        if normalize_attr_ws && (byte == b'\n' || byte == b'\t') {
            *decoded_len = decoded_len.checked_add(1).ok_or_else(xml_token_limit)?;
            validate_xml_token_length(*decoded_len)?;
            if let Some(buffer) = out {
                buffer.push(' ');
            }
            cursor = cursor.checked_add(1).ok_or_else(xml_token_limit)?;
            continue;
        }
        let ch = raw[cursor..]
            .chars()
            .next()
            .ok_or_else(|| malformed("invalid UTF-8 sequence in XML text"))?;
        if !is_xml_char(ch) {
            return Err(malformed("invalid XML character"));
        }
        let ch_len = ch.len_utf8();
        *decoded_len = decoded_len
            .checked_add(ch_len)
            .ok_or_else(xml_token_limit)?;
        validate_xml_token_length(*decoded_len)?;
        if let Some(buffer) = out {
            buffer.push(ch);
        }
        cursor = cursor.checked_add(ch_len).ok_or_else(xml_token_limit)?;
    }
    Ok(())
}

fn decode_entity(entity: &str) -> Result<char, DocsightError> {
    match entity {
        "amp" => Ok('&'),
        "lt" => Ok('<'),
        "gt" => Ok('>'),
        "quot" => Ok('"'),
        "apos" => Ok('\''),
        _ if entity.starts_with("#x") => {
            let hex = &entity[2..];
            if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(malformed(&format!(
                    "invalid hexadecimal character reference '&{entity};'"
                )));
            }
            let code = u32::from_str_radix(hex, 16)
                .map_err(|_| malformed("character reference out of range"))?;
            char_from_xml_codepoint(code)
        }
        _ if entity.starts_with('#') => {
            let dec = &entity[1..];
            if dec.is_empty() || !dec.bytes().all(|b| b.is_ascii_digit()) {
                return Err(malformed(&format!(
                    "invalid decimal character reference '&{entity};'"
                )));
            }
            let code = dec
                .parse::<u32>()
                .map_err(|_| malformed("character reference out of range"))?;
            char_from_xml_codepoint(code)
        }
        _ => Err(malformed(&format!(
            "unsupported or undeclared XML entity '&{entity};'"
        ))),
    }
}

fn char_from_xml_codepoint(code: u32) -> Result<char, DocsightError> {
    if code == 0 || (0xD800..=0xDFFF).contains(&code) {
        return Err(malformed("forbidden XML character reference"));
    }
    let ch = char::from_u32(code).ok_or_else(|| malformed("character reference out of range"))?;
    if !is_xml_char(ch) {
        return Err(malformed("forbidden XML character reference"));
    }
    Ok(ch)
}

fn normalize_line_endings(raw: &str) -> Cow<'_, str> {
    if !raw.contains('\r') {
        return Cow::Borrowed(raw);
    }
    let mut out = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut cursor = 0_usize;
    while cursor < bytes.len() {
        if bytes[cursor] == b'\r' {
            out.push('\n');
            cursor += if bytes.get(cursor + 1).copied() == Some(b'\n') {
                2
            } else {
                1
            };
        } else {
            let next_cr = bytes[cursor..]
                .iter()
                .position(|b| *b == b'\r')
                .map_or(bytes.len(), |offset| cursor + offset);
            out.push_str(&raw[cursor..next_cr]);
            cursor = next_cr;
        }
    }
    Cow::Owned(out)
}

fn validate_xml_chars(text: &str) -> Result<(), DocsightError> {
    if text
        .bytes()
        .all(|b| b >= 0x20 || matches!(b, b'\t' | b'\n' | b'\r'))
        && !text.contains('\u{fffe}')
        && !text.contains('\u{ffff}')
    {
        return Ok(());
    }
    if text.chars().all(is_xml_char) {
        Ok(())
    } else {
        Err(malformed("invalid XML character"))
    }
}

fn is_xml_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{0009}'
            | '\u{000A}'
            | '\u{000D}'
            | '\u{0020}'..='\u{D7FF}'
            | '\u{E000}'..='\u{FFFD}'
            | '\u{10000}'..='\u{10FFFF}'
    )
}

fn is_xml_whitespace(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
}

fn is_name_start_char(ch: char) -> bool {
    ch.is_ascii_alphabetic()
        || ch == '_'
        || ch == ':'
        || matches!(
            ch,
            '\u{C0}'..='\u{D6}'
                | '\u{D8}'..='\u{F6}'
                | '\u{F8}'..='\u{2FF}'
                | '\u{370}'..='\u{37D}'
                | '\u{37F}'..='\u{1FFF}'
                | '\u{200C}'..='\u{200D}'
                | '\u{2070}'..='\u{218F}'
                | '\u{2C00}'..='\u{2FEF}'
                | '\u{3001}'..='\u{D7FF}'
                | '\u{F900}'..='\u{FDCF}'
                | '\u{FDF0}'..='\u{FFFD}'
                | '\u{10000}'..='\u{EFFFF}'
        )
}

fn is_name_char(ch: char) -> bool {
    is_name_start_char(ch)
        || ch.is_ascii_digit()
        || ch == '-'
        || ch == '.'
        || ch == '\u{B7}'
        || matches!(ch, '\u{0300}'..='\u{036F}' | '\u{203F}'..='\u{2040}')
}

fn is_valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(is_name_start_char) && chars.all(is_name_char)
}

fn is_ncname_start_char(ch: char) -> bool {
    is_name_start_char(ch) && ch != ':'
}

fn validate_qname_syntax(name: &str) -> Result<(), DocsightError> {
    if let Some((prefix, local)) = name.split_once(':')
        && (!prefix.chars().next().is_some_and(is_ncname_start_char)
            || !local.chars().next().is_some_and(is_ncname_start_char)
            || local.contains(':'))
    {
        return Err(malformed(&format!("invalid qualified XML name '{name}'")));
    }
    Ok(())
}

fn validate_xml_token_length(length: usize) -> Result<(), DocsightError> {
    if length > MAX_XML_TOKEN_BYTES {
        return Err(xml_token_limit());
    }
    Ok(())
}

fn xml_depth_limit() -> DocsightError {
    DocsightError::ResourceLimit {
        resource: "XML element depth".to_owned(),
        limit: MAX_XML_DEPTH as u64,
    }
}

fn xml_token_limit() -> DocsightError {
    DocsightError::ResourceLimit {
        resource: "XML token bytes".to_owned(),
        limit: MAX_XML_TOKEN_BYTES as u64,
    }
}

fn malformed(message: &str) -> DocsightError {
    DocsightError::MalformedDocument {
        message: format!("invalid OOXML: {message}"),
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_XML_DEPTH, MAX_XML_TOKEN_BYTES, XmlEvent, XmlReader, validate_xml};
    use docsight_core::DocsightError;

    #[test]
    fn resolves_scoped_namespaces_and_default_unbinding() -> Result<(), DocsightError> {
        let xml = r#"<root xmlns="urn:default" xmlns:a="urn:a"><child a:k="v"><inner xmlns="" b="1"/></child><after/></root>"#;
        let mut reader = XmlReader::new(xml);
        let mut seen = Vec::new();
        loop {
            match reader.next_event()? {
                XmlEvent::Start(el) | XmlEvent::Empty(el) => {
                    seen.push((
                        el.name.local.to_owned(),
                        el.name.namespace.as_deref().map(str::to_owned),
                        el.attrs
                            .iter()
                            .map(|attr| {
                                (
                                    attr.name.local.to_owned(),
                                    attr.name.namespace.as_deref().map(str::to_owned),
                                    attr.value.as_ref().to_owned(),
                                )
                            })
                            .collect::<Vec<_>>(),
                    ));
                }
                XmlEvent::Eof => break,
                XmlEvent::End { .. } | XmlEvent::Text(_) => {}
            }
        }
        assert_eq!(seen[0].1.as_deref(), Some("urn:default"));
        assert_eq!(seen[1].1.as_deref(), Some("urn:default"));
        assert_eq!(
            seen[1].2,
            vec![("k".to_owned(), Some("urn:a".to_owned()), "v".to_owned())]
        );
        assert_eq!(seen[2].1, None);
        assert_eq!(seen[2].2, vec![("b".to_owned(), None, "1".to_owned())]);
        assert_eq!(seen[3].1.as_deref(), Some("urn:default"));
        Ok(())
    }

    #[test]
    fn decodes_valid_entities_and_rejects_invalid_references() -> Result<(), DocsightError> {
        let xml = r#"<root a="&quot;&#65;&#x42;&apos;">&amp;&lt;&gt;&#9;&#xA;&#x1F600;</root>"#;
        let mut reader = XmlReader::new(xml);
        let XmlEvent::Start(root) = reader.next_event()? else {
            return Err(DocsightError::MalformedDocument {
                message: "expected start".to_owned(),
            });
        };
        assert_eq!(root.attr_local("a"), Some("\"AB'"));
        let XmlEvent::Text(text) = reader.next_event()? else {
            return Err(DocsightError::MalformedDocument {
                message: "expected text".to_owned(),
            });
        };
        assert_eq!(text.as_ref(), "&<>\t\n\u{1f600}");

        for bad in [
            "<root>&#0;</root>",
            "<root>&#x0;</root>",
            "<root>&#xD800;</root>",
            "<root>&#xDFFF;</root>",
            "<root>&#x110000;</root>",
            "<root>&#xFFFE;</root>",
            "<root>&#xFFFF;</root>",
            "<root>&#x0B;</root>",
            "<root>&unknown;</root>",
            "<root>&amp</root>",
            "<root>&#;</root>",
            "<root>&#x;</root>",
        ] {
            assert!(
                matches!(
                    validate_xml(bad),
                    Err(DocsightError::MalformedDocument { .. })
                ),
                "expected rejection for {bad}"
            );
        }
        Ok(())
    }

    #[test]
    fn handles_cdata_comments_declarations_and_mismatched_tags() -> Result<(), DocsightError> {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?><root><!-- <!ENTITY sample> <!DOCTYPE x> --><![CDATA[<!DOCTYPE y>&amp;]]></root>"#;
        let mut reader = XmlReader::new(xml);
        assert!(matches!(reader.next_event()?, XmlEvent::Start(_)));
        let XmlEvent::Text(text) = reader.next_event()? else {
            return Err(DocsightError::MalformedDocument {
                message: "expected CDATA text".to_owned(),
            });
        };
        assert_eq!(text.as_ref(), "<!DOCTYPE y>&amp;");
        assert!(matches!(reader.next_event()?, XmlEvent::End { .. }));
        assert!(matches!(reader.next_event()?, XmlEvent::Eof));

        for bad in [
            "<!doctype root><root/>",
            "<!DOCTYPE root [<!ENTITY a \"b\">]><root/>",
            "<!ENTITY a \"b\"><root/>",
            "<!ELEMENT root EMPTY><root/>",
            "<!ATTLIST root id ID #IMPLIED><root/>",
            "<![INCLUDE[<root/>]]>",
            "<!-- <![CDATA[ --> <!DOCTYPE root><root/>",
            "<![CDATA[ <!-- ]]> <!ENTITY a \"b\"> --><root/>",
            "<!-- unclosed <!DOCTYPE root>",
            "<root><![CDATA[ unclosed <!ENTITY a \"b\">",
            "<root>",
            "<root><child/></unmatched>",
            "<root><a></b></root>",
            "<a:root/>",
        ] {
            assert!(
                matches!(
                    validate_xml(bad),
                    Err(DocsightError::MalformedDocument { .. })
                ),
                "expected rejection for {bad}"
            );
        }
        Ok(())
    }

    #[test]
    fn enforces_depth_and_token_boundaries() {
        let mut ok_depth = String::new();
        for _ in 0..MAX_XML_DEPTH {
            ok_depth.push_str("<e>");
        }
        for _ in 0..MAX_XML_DEPTH {
            ok_depth.push_str("</e>");
        }
        assert!(validate_xml(&ok_depth).is_ok());

        let mut bad_depth = String::new();
        for _ in 0..=MAX_XML_DEPTH {
            bad_depth.push_str("<e>");
        }
        for _ in 0..=MAX_XML_DEPTH {
            bad_depth.push_str("</e>");
        }
        assert!(matches!(
            validate_xml(&bad_depth),
            Err(DocsightError::ResourceLimit { resource, limit })
                if resource == "XML element depth" && limit == MAX_XML_DEPTH as u64
        ));

        let mut ok_empty_depth = String::new();
        for _ in 0..(MAX_XML_DEPTH - 1) {
            ok_empty_depth.push_str("<e>");
        }
        ok_empty_depth.push_str("<x/>");
        for _ in 0..(MAX_XML_DEPTH - 1) {
            ok_empty_depth.push_str("</e>");
        }
        assert!(validate_xml(&ok_empty_depth).is_ok());

        let mut bad_empty_depth = String::new();
        for _ in 0..MAX_XML_DEPTH {
            bad_empty_depth.push_str("<e>");
        }
        bad_empty_depth.push_str("<x/>");
        for _ in 0..MAX_XML_DEPTH {
            bad_empty_depth.push_str("</e>");
        }
        assert!(matches!(
            validate_xml(&bad_empty_depth),
            Err(DocsightError::ResourceLimit { resource, limit })
                if resource == "XML element depth" && limit == MAX_XML_DEPTH as u64
        ));

        let ok_token = format!("<r>{}</r>", "a".repeat(MAX_XML_TOKEN_BYTES));
        assert!(validate_xml(&ok_token).is_ok());

        let bad_token = format!("<r>{}</r>", "a".repeat(MAX_XML_TOKEN_BYTES + 1));
        assert!(matches!(
            validate_xml(&bad_token),
            Err(DocsightError::ResourceLimit { resource, limit })
                if resource == "XML token bytes" && limit == MAX_XML_TOKEN_BYTES as u64
        ));

        let overhead = "<r a=\"\"/>".len();
        let ok_tag = format!("<r a=\"{}\"/>", "v".repeat(MAX_XML_TOKEN_BYTES - overhead));
        assert_eq!(ok_tag.len(), MAX_XML_TOKEN_BYTES);
        assert!(validate_xml(&ok_tag).is_ok());

        let bad_tag = format!(
            "<r a=\"{}\"/>",
            "v".repeat(MAX_XML_TOKEN_BYTES - overhead + 1)
        );
        assert_eq!(bad_tag.len(), MAX_XML_TOKEN_BYTES + 1);
        assert!(matches!(
            validate_xml(&bad_tag),
            Err(DocsightError::ResourceLimit { resource, limit })
                if resource == "XML token bytes" && limit == MAX_XML_TOKEN_BYTES as u64
        ));

        assert!(matches!(
            validate_xml(r#"<w:123 xmlns:w="urn:w"/>"#),
            Err(DocsightError::MalformedDocument { .. })
        ));
    }
}
