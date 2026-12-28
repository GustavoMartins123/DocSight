use docsight_core::{DEFAULT_IO_WINDOW_BYTES, DocsightError};
use std::io::{BufRead, ErrorKind};
use std::sync::Arc;

pub const MAX_XML_DEPTH: usize = 64;
pub const MAX_XML_TOKEN_BYTES: usize = 1024 * 1024;

const XML_NS: &str = "http://www.w3.org/XML/1998/namespace";
const XMLNS_NS: &str = "http://www.w3.org/2000/xmlns/";
const TEXT_CHUNK_BYTES: usize = DEFAULT_IO_WINDOW_BYTES;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct QName {
    pub namespace: Option<Arc<str>>,
    pub local: String,
    pub raw: String,
}

impl QName {
    pub(crate) fn has_name(&self, namespace: &str, local: &str) -> bool {
        self.local == local && self.namespace.as_deref() == Some(namespace)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct XmlAttr {
    pub name: QName,
    pub value: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StartElement {
    pub name: QName,
    pub attrs: Vec<XmlAttr>,
    pub start: u64,
}

impl StartElement {
    pub(crate) fn has_name(&self, namespace: &str, local: &str) -> bool {
        self.name.has_name(namespace, local)
    }

    pub(crate) fn attr(&self, namespace: &str, local: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|attr| attr.name.has_name(namespace, local))
            .map(|attr| attr.value.as_str())
    }

    pub(crate) fn attr_local(&self, local: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|attr| attr.name.namespace.is_none() && attr.name.local == local)
            .map(|attr| attr.value.as_str())
    }

    pub(crate) fn attr_ns_or_local(&self, namespace: &str, local: &str) -> Option<&str> {
        self.attr(namespace, local)
            .or_else(|| self.attr_local(local))
    }

    pub(crate) fn attr_any_local(&self, local: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|attr| attr.name.local == local)
            .map(|attr| attr.value.as_str())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum XmlEvent {
    Start(StartElement),
    Empty(StartElement),
    End { name: QName, start: u64 },
    Text(String),
    Eof,
}

struct OpenTag {
    raw: String,
    ns_frame_len: usize,
}

struct RawAttr {
    raw_name: String,
    value: String,
}

pub(crate) struct XmlReader<R> {
    reader: R,
    buf: Vec<u8>,
    pos: usize,
    filled: usize,
    eof: bool,
    stream_offset: u64,
    bom_checked: bool,
    in_cdata: bool,
    saw_root: bool,
    root_closed: bool,
    at_prolog_start: bool,
    open_tags: Vec<OpenTag>,
    ns_stack: Vec<(String, Option<Arc<str>>)>,
    last_empty_ns: Vec<(String, Option<Arc<str>>)>,
    xml_ns: Arc<str>,
    xmlns_ns: Arc<str>,
}

impl<R: BufRead> XmlReader<R> {
    pub(crate) fn new(reader: R) -> Self {
        Self {
            reader,
            buf: Vec::new(),
            pos: 0,
            filled: 0,
            eof: false,
            stream_offset: 0,
            bom_checked: false,
            in_cdata: false,
            saw_root: false,
            root_closed: false,
            at_prolog_start: true,
            open_tags: Vec::new(),
            ns_stack: Vec::new(),
            last_empty_ns: Vec::new(),
            xml_ns: Arc::from(XML_NS),
            xmlns_ns: Arc::from(XMLNS_NS),
        }
    }

    pub(crate) fn into_inner(self) -> R {
        self.reader
    }

    pub(crate) fn resolve_prefix(&self, prefix: &str) -> Option<&str> {
        if prefix == "xml" {
            return Some(XML_NS);
        }
        if prefix == "xmlns" {
            return Some(XMLNS_NS);
        }
        for (bound_prefix, uri) in self.last_empty_ns.iter().rev() {
            if bound_prefix == prefix {
                return uri.as_deref();
            }
        }
        for (bound_prefix, uri) in self.ns_stack.iter().rev() {
            if bound_prefix == prefix {
                return uri.as_deref();
            }
        }
        None
    }

    pub(crate) fn next_event(&mut self) -> Result<XmlEvent, DocsightError> {
        self.read_next(true)
    }

    pub(crate) fn finish_validating(&mut self) -> Result<(), DocsightError> {
        loop {
            if matches!(self.read_next(false)?, XmlEvent::Eof) {
                return Ok(());
            }
        }
    }

    fn buffered(&self) -> &[u8] {
        &self.buf[self.pos..self.filled]
    }

    fn consume_bytes(&mut self, count: usize) {
        let step = count.min(self.filled.saturating_sub(self.pos));
        self.pos += step;
        self.stream_offset = self.stream_offset.saturating_add(step as u64);
    }

    fn fill_more(&mut self) -> Result<usize, DocsightError> {
        if self.eof {
            return Ok(0);
        }
        if self.pos > 0 {
            self.buf.copy_within(self.pos..self.filled, 0);
            self.filled -= self.pos;
            self.pos = 0;
            self.buf.truncate(self.filled);
        }
        loop {
            match self.reader.fill_buf() {
                Ok([]) => {
                    self.eof = true;
                    return Ok(0);
                }
                Ok(chunk) => {
                    let take = chunk.len().min(DEFAULT_IO_WINDOW_BYTES);
                    self.buf.extend_from_slice(&chunk[..take]);
                    self.filled += take;
                    self.reader.consume(take);
                    return Ok(take);
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => {
                    return Err(malformed(&format!("failed to read XML stream: {error}")));
                }
            }
        }
    }

    fn ensure_available(&mut self, min_bytes: usize) -> Result<bool, DocsightError> {
        while self.buffered().len() < min_bytes && !self.eof {
            if self.fill_more()? == 0 {
                break;
            }
        }
        Ok(self.buffered().len() >= min_bytes)
    }

    fn read_next(&mut self, emit_data: bool) -> Result<XmlEvent, DocsightError> {
        self.last_empty_ns.clear();
        if !self.bom_checked {
            self.bom_checked = true;
            let _ = self.ensure_available(3)?;
            if self.buffered().starts_with(&[0xEF, 0xBB, 0xBF]) {
                self.consume_bytes(3);
            }
        }

        loop {
            if self.in_cdata {
                if let Some(chunk) = self.read_cdata_chunk(emit_data)? {
                    if emit_data {
                        return Ok(XmlEvent::Text(chunk));
                    }
                    continue;
                }
                continue;
            }

            if !self.ensure_available(1)? {
                if !self.open_tags.is_empty() {
                    return Err(malformed("unclosed XML element"));
                }
                if !self.saw_root {
                    return Err(malformed("empty XML document"));
                }
                return Ok(XmlEvent::Eof);
            }

            if self.buffered()[0] != b'<' {
                self.at_prolog_start = false;
                if let Some(chunk) = self.read_text_chunk(emit_data)?
                    && emit_data
                {
                    return Ok(XmlEvent::Text(chunk));
                }
                continue;
            }

            let start = self.stream_offset;
            if !self.ensure_available(2)? {
                return Err(malformed("unterminated XML markup"));
            }
            let marker = self.buffered()[1];
            if marker == b'!' {
                let _ = self.ensure_available(9)?;
                if self.buffered().starts_with(b"<!--") {
                    self.skip_comment()?;
                    self.at_prolog_start = false;
                    continue;
                }
                if self.buffered().starts_with(b"<![CDATA[") {
                    if self.open_tags.is_empty() {
                        return Err(malformed("CDATA section outside the root XML element"));
                    }
                    self.consume_bytes(9);
                    self.in_cdata = true;
                    self.at_prolog_start = false;
                    continue;
                }
                return Err(DocsightError::MalformedDocument {
                    message: "invalid OOXML: DTD or entity declarations are forbidden".to_owned(),
                });
            }

            if marker == b'?' {
                self.skip_pi()?;
                self.at_prolog_start = false;
                continue;
            }

            self.at_prolog_start = false;
            if marker == b'/' {
                let raw_tag = self.read_markup_tag(false)?;
                return self.parse_end_tag(&raw_tag, start);
            }
            let raw_tag = self.read_markup_tag(true)?;
            return self.parse_start_or_empty_tag(&raw_tag, start, emit_data);
        }
    }

    fn read_text_chunk(&mut self, emit_data: bool) -> Result<Option<String>, DocsightError> {
        let outside_root = self.open_tags.is_empty();
        let emit_text = emit_data && !outside_root;
        let mut out = String::new();
        let mut produced_any = false;

        while out.len() < TEXT_CHUNK_BYTES {
            if !self.ensure_available(1)? {
                break;
            }
            if self.buffered()[0] == b'<' {
                break;
            }
            let avail_len = self.buffered().len();
            let stop_lt = self.buffered()[..avail_len]
                .iter()
                .position(|&b| b == b'<')
                .unwrap_or(avail_len);
            let window_len = stop_lt.min(TEXT_CHUNK_BYTES.saturating_sub(out.len()).max(4));
            let slice = &self.buf[self.pos..self.pos + window_len];

            let valid_len = match std::str::from_utf8(slice) {
                Ok(_) => slice.len(),
                Err(error) => {
                    if error.error_len().is_some() {
                        if error.valid_up_to() == 0 {
                            return Err(malformed("invalid UTF-8 sequence in XML stream"));
                        }
                        error.valid_up_to()
                    } else if error.valid_up_to() > 0 {
                        error.valid_up_to()
                    } else {
                        let read = self.fill_more()?;
                        if read == 0 {
                            return Err(malformed("truncated UTF-8 sequence in XML stream"));
                        }
                        continue;
                    }
                }
            };

            let mut cursor = 0_usize;
            let mut need_more = false;
            let mut made_progress = false;
            while cursor < valid_len && out.len() < TEXT_CHUNK_BYTES {
                let remaining_all = self.buffered();
                let abs = cursor;
                let byte = remaining_all[abs];
                if byte == b'&' {
                    let search_start = abs + 1;
                    let search_end = remaining_all[search_start..]
                        .iter()
                        .position(|&b| b == b'<')
                        .map_or(remaining_all.len(), |offset| search_start + offset);
                    let semi_rel = remaining_all[search_start..search_end]
                        .iter()
                        .position(|&b| b == b';');
                    if let Some(rel) = semi_rel {
                        if rel > MAX_XML_TOKEN_BYTES {
                            return Err(xml_token_limit());
                        }
                        let entity_bytes = &remaining_all[search_start..search_start + rel];
                        let entity = std::str::from_utf8(entity_bytes)
                            .map_err(|_| malformed("invalid UTF-8 in XML entity reference"))?;
                        let ch = decode_entity(entity)?;
                        if outside_root && !ch.is_ascii_whitespace() {
                            return Err(malformed("unexpected text outside the root XML element"));
                        }
                        if emit_text {
                            out.push(ch);
                        }
                        cursor += rel + 2;
                        produced_any = true;
                        made_progress = true;
                        continue;
                    }
                    if search_end.saturating_sub(search_start) > MAX_XML_TOKEN_BYTES {
                        return Err(xml_token_limit());
                    }
                    if search_end == remaining_all.len() && !self.eof {
                        need_more = true;
                        break;
                    }
                    return Err(malformed("unterminated XML entity reference"));
                }
                if byte == b'\r' {
                    if abs + 1 >= remaining_all.len() && !self.eof {
                        need_more = true;
                        break;
                    }
                    let next_is_lf = remaining_all.get(abs + 1).copied() == Some(b'\n');
                    if emit_text {
                        out.push('\n');
                    }
                    cursor += if next_is_lf { 2 } else { 1 };
                    produced_any = true;
                    made_progress = true;
                    continue;
                }
                if byte == b']' {
                    if abs + 2 >= remaining_all.len() && !self.eof {
                        need_more = true;
                        break;
                    }
                    if remaining_all[abs..].starts_with(b"]]>") {
                        return Err(malformed("invalid ']]>' sequence in character data"));
                    }
                    if outside_root {
                        return Err(malformed("unexpected text outside the root XML element"));
                    }
                    if emit_text {
                        out.push(']');
                    }
                    cursor += 1;
                    produced_any = true;
                    made_progress = true;
                    continue;
                }

                let run_start = cursor;
                while cursor < valid_len {
                    let b = self.buf[self.pos + cursor];
                    if b == b'&' || b == b'\r' || b == b']' {
                        break;
                    }
                    cursor += 1;
                }
                let segment_bytes = &self.buf[self.pos + run_start..self.pos + cursor];
                let segment = std::str::from_utf8(segment_bytes)
                    .map_err(|_| malformed("invalid UTF-8 sequence in XML stream"))?;
                if outside_root {
                    if !segment.bytes().all(is_xml_whitespace) {
                        return Err(malformed("unexpected text outside the root XML element"));
                    }
                } else {
                    validate_xml_chars(segment)?;
                    if emit_text {
                        out.push_str(segment);
                    }
                }
                produced_any = true;
                made_progress = true;
            }

            if cursor > 0 {
                self.consume_bytes(cursor);
            }
            if need_more {
                if made_progress || produced_any {
                    break;
                }
                let read = self.fill_more()?;
                if read == 0 {
                    continue;
                }
                continue;
            }
            if !made_progress {
                break;
            }
        }

        if outside_root {
            return Ok(None);
        }
        if produced_any && emit_data {
            Ok(Some(out))
        } else {
            Ok(None)
        }
    }

    fn read_cdata_chunk(&mut self, emit_data: bool) -> Result<Option<String>, DocsightError> {
        let mut out = String::new();
        let mut produced_any = false;
        while out.len() < TEXT_CHUNK_BYTES {
            if !self.ensure_available(1)? {
                return Err(malformed("unterminated XML declaration"));
            }
            if self.buffered().len() < 3 && !self.eof {
                let _ = self.fill_more()?;
            }
            if self.buffered().starts_with(b"]]>") {
                self.consume_bytes(3);
                self.in_cdata = false;
                break;
            }
            let avail_len = self.buffered().len();
            let window_len = avail_len.min(TEXT_CHUNK_BYTES.saturating_sub(out.len()).max(4));
            let slice = &self.buf[self.pos..self.pos + window_len];
            let valid_len = match std::str::from_utf8(slice) {
                Ok(_) => slice.len(),
                Err(error) => {
                    if error.error_len().is_some() {
                        if error.valid_up_to() == 0 {
                            return Err(malformed("invalid UTF-8 sequence in CDATA section"));
                        }
                        error.valid_up_to()
                    } else if error.valid_up_to() > 0 {
                        error.valid_up_to()
                    } else {
                        let read = self.fill_more()?;
                        if read == 0 {
                            return Err(malformed("truncated UTF-8 sequence in CDATA section"));
                        }
                        continue;
                    }
                }
            };

            let mut cursor = 0_usize;
            let mut need_more = false;
            let mut closed = false;
            let mut made_progress = false;
            while cursor < valid_len && out.len() < TEXT_CHUNK_BYTES {
                let remaining_all = self.buffered();
                let byte = remaining_all[cursor];
                if byte == b']' {
                    if cursor + 2 >= remaining_all.len() && !self.eof {
                        need_more = true;
                        break;
                    }
                    if remaining_all[cursor..].starts_with(b"]]>") {
                        closed = true;
                        break;
                    }
                    if emit_data {
                        out.push(']');
                    }
                    cursor += 1;
                    produced_any = true;
                    made_progress = true;
                    continue;
                }
                if byte == b'\r' {
                    if cursor + 1 >= remaining_all.len() && !self.eof {
                        need_more = true;
                        break;
                    }
                    let next_is_lf = remaining_all.get(cursor + 1).copied() == Some(b'\n');
                    if emit_data {
                        out.push('\n');
                    }
                    cursor += if next_is_lf { 2 } else { 1 };
                    produced_any = true;
                    made_progress = true;
                    continue;
                }
                let run_start = cursor;
                while cursor < valid_len {
                    let b = self.buf[self.pos + cursor];
                    if b == b']' || b == b'\r' {
                        break;
                    }
                    cursor += 1;
                }
                let segment =
                    std::str::from_utf8(&self.buf[self.pos + run_start..self.pos + cursor])
                        .map_err(|_| malformed("invalid UTF-8 sequence in CDATA section"))?;
                validate_xml_chars(segment)?;
                if emit_data {
                    out.push_str(segment);
                }
                produced_any = true;
                made_progress = true;
            }
            if cursor > 0 {
                self.consume_bytes(cursor);
            }
            if closed {
                self.consume_bytes(3);
                self.in_cdata = false;
                break;
            }
            if need_more {
                if made_progress || produced_any {
                    break;
                }
                if self.fill_more()? == 0 {
                    return Err(malformed("unterminated XML declaration"));
                }
                continue;
            }
            if !made_progress {
                break;
            }
        }

        if produced_any && emit_data {
            Ok(Some(out))
        } else {
            Ok(None)
        }
    }

    fn skip_comment(&mut self) -> Result<(), DocsightError> {
        self.consume_bytes(4);
        loop {
            if !self.ensure_available(1)? {
                return Err(malformed("unterminated XML declaration"));
            }
            if self.buffered().len() < 3 && !self.eof {
                let _ = self.fill_more()?;
            }
            let avail_len = self.buffered().len();
            let slice = &self.buf[self.pos..self.pos + avail_len];
            let valid_len = match std::str::from_utf8(slice) {
                Ok(_) => slice.len(),
                Err(error) => {
                    if error.error_len().is_some() {
                        if error.valid_up_to() == 0 {
                            return Err(malformed("invalid UTF-8 sequence in XML comment"));
                        }
                        error.valid_up_to()
                    } else if error.valid_up_to() > 0 {
                        error.valid_up_to()
                    } else {
                        if self.fill_more()? == 0 {
                            return Err(malformed("truncated UTF-8 sequence in XML comment"));
                        }
                        continue;
                    }
                }
            };
            let mut cursor = 0_usize;
            while cursor < valid_len {
                let remaining_all = self.buffered();
                if remaining_all[cursor] == b'-' {
                    if cursor + 2 >= remaining_all.len() && !self.eof {
                        break;
                    }
                    if remaining_all[cursor..].starts_with(b"-->") {
                        self.consume_bytes(cursor + 3);
                        return Ok(());
                    }
                    if remaining_all[cursor..].starts_with(b"--") {
                        return Err(malformed("comment must not contain '--'"));
                    }
                    cursor += 1;
                    continue;
                }
                let run_start = cursor;
                while cursor < valid_len && self.buf[self.pos + cursor] != b'-' {
                    cursor += 1;
                }
                let segment =
                    std::str::from_utf8(&self.buf[self.pos + run_start..self.pos + cursor])
                        .map_err(|_| malformed("invalid UTF-8 sequence in XML comment"))?;
                validate_xml_chars(segment)?;
            }
            if cursor == 0 {
                if self.fill_more()? == 0 {
                    return Err(malformed("unterminated XML declaration"));
                }
            } else {
                self.consume_bytes(cursor);
            }
        }
    }

    fn skip_pi(&mut self) -> Result<(), DocsightError> {
        self.consume_bytes(2);
        let mut target_buf = Vec::new();
        let mut reading_target = true;
        loop {
            if !self.ensure_available(1)? {
                return Err(malformed("unterminated XML declaration"));
            }
            if self.buffered().len() < 2 && !self.eof {
                let _ = self.fill_more()?;
            }
            let avail_len = self.buffered().len();
            let slice = &self.buf[self.pos..self.pos + avail_len];
            let valid_len = match std::str::from_utf8(slice) {
                Ok(_) => slice.len(),
                Err(error) => {
                    if error.error_len().is_some() {
                        if error.valid_up_to() == 0 {
                            return Err(malformed("invalid UTF-8 sequence in XML PI"));
                        }
                        error.valid_up_to()
                    } else if error.valid_up_to() > 0 {
                        error.valid_up_to()
                    } else {
                        if self.fill_more()? == 0 {
                            return Err(malformed("truncated UTF-8 sequence in XML PI"));
                        }
                        continue;
                    }
                }
            };
            let mut cursor = 0_usize;
            while cursor < valid_len {
                let remaining_all = self.buffered();
                let byte = remaining_all[cursor];
                if byte == b'?' {
                    if cursor + 1 >= remaining_all.len() && !self.eof {
                        break;
                    }
                    if remaining_all[cursor..].starts_with(b"?>") {
                        if reading_target {
                            target_buf.extend_from_slice(&remaining_all[..cursor]);
                            self.validate_pi_target(&target_buf)?;
                        }
                        self.consume_bytes(cursor + 2);
                        return Ok(());
                    }
                }
                if reading_target {
                    if is_xml_whitespace(byte) {
                        if target_buf.len().saturating_add(cursor) > MAX_XML_TOKEN_BYTES {
                            return Err(xml_token_limit());
                        }
                        target_buf.extend_from_slice(&remaining_all[..cursor]);
                        self.validate_pi_target(&target_buf)?;
                        target_buf.clear();
                        reading_target = false;
                    } else if target_buf.len().saturating_add(cursor + 1) > MAX_XML_TOKEN_BYTES {
                        return Err(xml_token_limit());
                    }
                }
                cursor += 1;
            }
            if cursor == 0 {
                if self.fill_more()? == 0 {
                    return Err(malformed("unterminated XML declaration"));
                }
            } else {
                let chunk = std::str::from_utf8(&self.buf[self.pos..self.pos + cursor])
                    .map_err(|_| malformed("invalid UTF-8 sequence in XML PI"))?;
                validate_xml_chars(chunk)?;
                if reading_target {
                    target_buf.extend_from_slice(&self.buf[self.pos..self.pos + cursor]);
                }
                self.consume_bytes(cursor);
            }
        }
    }

    fn validate_pi_target(&self, raw: &[u8]) -> Result<(), DocsightError> {
        let target = std::str::from_utf8(raw)
            .map_err(|_| malformed("invalid UTF-8 in processing instruction target"))?;
        if target.is_empty() || !is_valid_name(target) {
            return Err(malformed("invalid processing instruction target"));
        }
        if target.eq_ignore_ascii_case("xml") && !self.at_prolog_start {
            return Err(malformed(
                "XML declaration is only allowed at the document start",
            ));
        }
        Ok(())
    }

    fn read_markup_tag(&mut self, allow_quotes: bool) -> Result<String, DocsightError> {
        let mut raw = Vec::new();
        let mut quote: Option<u8> = None;
        loop {
            if !self.ensure_available(1)? {
                return Err(malformed("unterminated XML tag"));
            }
            let avail = self.buffered();
            let mut found_end = None;
            for (idx, &byte) in avail.iter().enumerate() {
                if raw.len().saturating_add(idx + 1) > MAX_XML_TOKEN_BYTES {
                    return Err(xml_token_limit());
                }
                if allow_quotes {
                    if let Some(q) = quote {
                        if byte == q {
                            quote = None;
                        }
                        continue;
                    }
                    if byte == b'"' || byte == b'\'' {
                        quote = Some(byte);
                        continue;
                    }
                }
                if byte == b'>' {
                    found_end = Some(idx + 1);
                    break;
                }
            }
            if let Some(len) = found_end {
                raw.extend_from_slice(&avail[..len]);
                self.consume_bytes(len);
                break;
            }
            let len = avail.len();
            raw.extend_from_slice(avail);
            self.consume_bytes(len);
        }
        String::from_utf8(raw).map_err(|_| malformed("invalid UTF-8 sequence in XML tag"))
    }

    fn parse_end_tag(&mut self, tag: &str, start: u64) -> Result<XmlEvent, DocsightError> {
        let bytes = tag.as_bytes();
        let mut cursor = 2_usize;
        let raw = read_name_from(tag, &mut cursor)?;
        skip_ws_bytes(bytes, &mut cursor);
        if bytes.get(cursor).copied() != Some(b'>') || cursor + 1 != bytes.len() {
            return Err(malformed("unterminated closing XML tag"));
        }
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
        Ok(XmlEvent::End { name, start })
    }

    fn parse_start_or_empty_tag(
        &mut self,
        tag: &str,
        start: u64,
        emit_data: bool,
    ) -> Result<XmlEvent, DocsightError> {
        if self.open_tags.is_empty() && self.root_closed {
            return Err(malformed("multiple root XML elements are forbidden"));
        }
        let bytes = tag.as_bytes();
        let mut cursor = 1_usize;
        let raw_name = read_name_from(tag, &mut cursor)?;
        validate_qname_syntax(raw_name)?;
        let mut raw_attrs = Vec::new();
        let mut self_closing = false;

        loop {
            let ws_start = cursor;
            skip_ws_bytes(bytes, &mut cursor);
            let had_ws = cursor > ws_start;
            let byte = bytes
                .get(cursor)
                .copied()
                .ok_or_else(|| malformed("unterminated XML tag"))?;
            if byte == b'>' {
                break;
            }
            if byte == b'/' {
                let close = cursor.checked_add(1).ok_or_else(xml_token_limit)?;
                if bytes.get(close).copied() != Some(b'>') {
                    return Err(malformed("malformed self-closing XML tag"));
                }
                self_closing = true;
                break;
            }
            if !had_ws {
                return Err(malformed("missing whitespace before XML attribute"));
            }
            let attr_name = read_name_from(tag, &mut cursor)?;
            validate_qname_syntax(attr_name)?;
            validate_xml_token_length(attr_name.len())?;
            skip_ws_bytes(bytes, &mut cursor);
            if bytes.get(cursor).copied() != Some(b'=') {
                return Err(malformed("missing '=' after XML attribute name"));
            }
            cursor = cursor.checked_add(1).ok_or_else(xml_token_limit)?;
            skip_ws_bytes(bytes, &mut cursor);
            let quote = bytes
                .get(cursor)
                .copied()
                .filter(|b| *b == b'"' || *b == b'\'')
                .ok_or_else(|| malformed("XML attribute value must be quoted"))?;
            cursor = cursor.checked_add(1).ok_or_else(xml_token_limit)?;
            let val_start = cursor;
            while let Some(current) = bytes.get(cursor).copied() {
                if current == quote {
                    break;
                }
                if current == b'<' {
                    return Err(malformed("XML attribute value must not contain '<'"));
                }
                cursor = cursor.checked_add(1).ok_or_else(xml_token_limit)?;
            }
            if bytes.get(cursor).copied() != Some(quote) {
                return Err(malformed("unterminated XML attribute value"));
            }
            let raw_val = tag
                .get(val_start..cursor)
                .ok_or_else(|| malformed("invalid UTF-8 boundary in XML attribute"))?;
            validate_xml_token_length(raw_val.len())?;
            let is_ns_decl = attr_name == "xmlns" || attr_name.starts_with("xmlns:");
            let decoded_val = decode_attr_value(raw_val, emit_data || is_ns_decl)?;
            raw_attrs.push(RawAttr {
                raw_name: attr_name.to_owned(),
                value: decoded_val,
            });
            cursor = cursor.checked_add(1).ok_or_else(xml_token_limit)?;
        }

        let ns_frame_len = self.ns_stack.len();
        let mut declared_prefixes: Vec<String> = Vec::new();
        for attr in &raw_attrs {
            if attr.raw_name == "xmlns" {
                if declared_prefixes.iter().any(String::is_empty) {
                    return Err(malformed("duplicate default namespace declaration"));
                }
                declared_prefixes.push(String::new());
                if attr.value == XMLNS_NS || attr.value == XML_NS {
                    return Err(malformed("default namespace cannot use a reserved URI"));
                }
                let binding =
                    (!attr.value.is_empty()).then(|| Arc::<str>::from(attr.value.as_str()));
                self.ns_stack.push((String::new(), binding));
            } else if let Some(prefix) = attr.raw_name.strip_prefix("xmlns:") {
                if declared_prefixes.iter().any(|p| p == prefix) {
                    return Err(malformed(&format!(
                        "duplicate namespace declaration for prefix '{prefix}'"
                    )));
                }
                declared_prefixes.push(prefix.to_owned());
                if attr.value.is_empty() {
                    return Err(malformed(&format!(
                        "namespace prefix '{prefix}' cannot be unbound"
                    )));
                }
                if prefix == "xmlns" {
                    return Err(malformed("prefix 'xmlns' cannot be declared"));
                }
                if prefix == "xml" && attr.value != XML_NS {
                    return Err(malformed("prefix 'xml' must bind to the XML namespace"));
                }
                if prefix != "xml" && (attr.value == XML_NS || attr.value == XMLNS_NS) {
                    return Err(malformed("reserved namespace URI cannot be rebound"));
                }
                self.ns_stack.push((
                    prefix.to_owned(),
                    Some(Arc::<str>::from(attr.value.as_str())),
                ));
            }
        }

        let elem_name = self.resolve_element_name(raw_name)?;
        let mut attrs = if emit_data {
            Vec::with_capacity(raw_attrs.len())
        } else {
            Vec::new()
        };
        let mut seen_attrs: Vec<(Option<Arc<str>>, String)> = Vec::with_capacity(raw_attrs.len());
        for attr in raw_attrs {
            if attr.raw_name == "xmlns" || attr.raw_name.starts_with("xmlns:") {
                continue;
            }
            let attr_qname = self.resolve_attr_name(&attr.raw_name)?;
            if seen_attrs
                .iter()
                .any(|(ns, local)| *local == attr_qname.local && *ns == attr_qname.namespace)
            {
                return Err(malformed(&format!(
                    "duplicate XML attribute '{}'",
                    attr.raw_name
                )));
            }
            seen_attrs.push((attr_qname.namespace.clone(), attr_qname.local.clone()));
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
        if self.open_tags.is_empty() {
            self.saw_root = true;
        }
        if self_closing {
            if emit_data && self.ns_stack.len() > ns_frame_len {
                self.last_empty_ns
                    .extend_from_slice(&self.ns_stack[ns_frame_len..]);
            }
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
            raw: raw_name.to_owned(),
            ns_frame_len,
        });
        Ok(XmlEvent::Start(StartElement {
            name: elem_name,
            attrs,
            start,
        }))
    }

    fn resolve_element_name(&self, raw: &str) -> Result<QName, DocsightError> {
        if let Some((prefix, local)) = raw.split_once(':') {
            let namespace = self.lookup_prefix(prefix)?;
            Ok(QName {
                namespace,
                local: local.to_owned(),
                raw: raw.to_owned(),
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
                local: raw.to_owned(),
                raw: raw.to_owned(),
            })
        }
    }

    fn resolve_attr_name(&self, raw: &str) -> Result<QName, DocsightError> {
        if let Some((prefix, local)) = raw.split_once(':') {
            let namespace = self.lookup_prefix(prefix)?;
            Ok(QName {
                namespace,
                local: local.to_owned(),
                raw: raw.to_owned(),
            })
        } else {
            Ok(QName {
                namespace: None,
                local: raw.to_owned(),
                raw: raw.to_owned(),
            })
        }
    }

    fn lookup_prefix(&self, prefix: &str) -> Result<Option<Arc<str>>, DocsightError> {
        if prefix == "xml" {
            return Ok(Some(Arc::clone(&self.xml_ns)));
        }
        if prefix == "xmlns" {
            return Ok(Some(Arc::clone(&self.xmlns_ns)));
        }
        self.ns_stack
            .iter()
            .rev()
            .find(|(bound, _)| bound == prefix)
            .map(|(_, uri)| uri.clone())
            .ok_or_else(|| malformed(&format!("unbound XML namespace prefix '{prefix}'")))
    }
}

#[cfg(test)]
pub(crate) fn validate_xml_stream<R: BufRead>(reader: R) -> Result<(), DocsightError> {
    let mut xml = XmlReader::new(reader);
    xml.finish_validating()
}

#[cfg(test)]
pub(crate) fn validate_xml(xml: &str) -> Result<(), DocsightError> {
    validate_xml_stream(std::io::Cursor::new(xml.as_bytes()))
}

fn read_name_from<'a>(input: &'a str, cursor: &mut usize) -> Result<&'a str, DocsightError> {
    let start = *cursor;
    let rest = input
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
    input
        .get(start..end)
        .ok_or_else(|| malformed("invalid UTF-8 boundary in XML name"))
}

fn skip_ws_bytes(bytes: &[u8], cursor: &mut usize) {
    while bytes.get(*cursor).copied().is_some_and(is_xml_whitespace) {
        *cursor = cursor.saturating_add(1);
    }
}

fn decode_attr_value(raw: &str, emit_data: bool) -> Result<String, DocsightError> {
    if !raw
        .bytes()
        .any(|b| b == b'&' || b == b'\r' || b == b'\n' || b == b'\t')
    {
        validate_xml_chars(raw)?;
        return Ok(if emit_data {
            raw.to_owned()
        } else {
            String::new()
        });
    }
    let mut out = if emit_data {
        Some(String::with_capacity(raw.len()))
    } else {
        None
    };
    let mut decoded_len = 0_usize;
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
            decoded_len = decoded_len
                .checked_add(ch.len_utf8())
                .ok_or_else(xml_token_limit)?;
            validate_xml_token_length(decoded_len)?;
            if let Some(buffer) = &mut out {
                buffer.push(ch);
            }
            cursor = cursor
                .checked_add(rel_semi + 2)
                .ok_or_else(xml_token_limit)?;
            continue;
        }
        if byte == b'\r' {
            let next_is_lf = bytes.get(cursor + 1).copied() == Some(b'\n');
            decoded_len = decoded_len.checked_add(1).ok_or_else(xml_token_limit)?;
            validate_xml_token_length(decoded_len)?;
            if let Some(buffer) = &mut out {
                buffer.push(' ');
            }
            cursor = cursor
                .checked_add(if next_is_lf { 2 } else { 1 })
                .ok_or_else(xml_token_limit)?;
            continue;
        }
        if byte == b'\n' || byte == b'\t' {
            decoded_len = decoded_len.checked_add(1).ok_or_else(xml_token_limit)?;
            validate_xml_token_length(decoded_len)?;
            if let Some(buffer) = &mut out {
                buffer.push(' ');
            }
            cursor = cursor.checked_add(1).ok_or_else(xml_token_limit)?;
            continue;
        }
        let ch = raw[cursor..]
            .chars()
            .next()
            .ok_or_else(|| malformed("invalid UTF-8 sequence in XML attribute"))?;
        if !is_xml_char(ch) {
            return Err(malformed("invalid XML character"));
        }
        decoded_len = decoded_len
            .checked_add(ch.len_utf8())
            .ok_or_else(xml_token_limit)?;
        validate_xml_token_length(decoded_len)?;
        if let Some(buffer) = &mut out {
            buffer.push(ch);
        }
        cursor = cursor
            .checked_add(ch.len_utf8())
            .ok_or_else(xml_token_limit)?;
    }
    Ok(out.unwrap_or_default())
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

fn is_xml_whitespace(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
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
    use super::{
        MAX_XML_DEPTH, MAX_XML_TOKEN_BYTES, XmlEvent, XmlReader, validate_xml, validate_xml_stream,
    };
    use docsight_core::DocsightError;
    use std::io::{self, BufRead, Cursor, Read};

    struct ChunkedReader<'a> {
        bytes: &'a [u8],
        cursor: usize,
        chunk_size: usize,
    }

    impl Read for ChunkedReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let chunk = self.fill_buf()?;
            let copy = chunk.len().min(buf.len());
            buf[..copy].copy_from_slice(&chunk[..copy]);
            self.consume(copy);
            Ok(copy)
        }
    }

    impl BufRead for ChunkedReader<'_> {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            let rem = &self.bytes[self.cursor..];
            let end = rem.len().min(self.chunk_size);
            Ok(&rem[..end])
        }

        fn consume(&mut self, amt: usize) {
            self.cursor = (self.cursor + amt).min(self.bytes.len());
        }
    }

    #[test]
    fn resolves_scoped_namespaces_and_default_unbinding() -> Result<(), DocsightError> {
        let xml = r#"<root xmlns="urn:default" xmlns:a="urn:a"><child a:k="v"><inner xmlns="" b="1"/></child><after/></root>"#;
        let mut reader = XmlReader::new(Cursor::new(xml.as_bytes()));
        let mut seen = Vec::new();
        loop {
            match reader.next_event()? {
                XmlEvent::Start(el) | XmlEvent::Empty(el) => {
                    seen.push((
                        el.name.local.clone(),
                        el.name.namespace.as_deref().map(str::to_owned),
                        el.attrs
                            .iter()
                            .map(|attr| {
                                (
                                    attr.name.local.clone(),
                                    attr.name.namespace.as_deref().map(str::to_owned),
                                    attr.value.clone(),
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
        let mut reader = XmlReader::new(Cursor::new(xml.as_bytes()));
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
        assert_eq!(text, "&<>\t\n\u{1f600}");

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
        let mut reader = XmlReader::new(Cursor::new(xml.as_bytes()));
        assert!(matches!(reader.next_event()?, XmlEvent::Start(_)));
        let XmlEvent::Text(text) = reader.next_event()? else {
            return Err(DocsightError::MalformedDocument {
                message: "expected CDATA text".to_owned(),
            });
        };
        assert_eq!(text, "<!DOCTYPE y>&amp;");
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
    fn streams_chunk_boundaries_and_long_text_without_token_rejection() -> Result<(), DocsightError>
    {
        let sample = "\u{feff}<?xml version=\"1.0\" encoding=\"UTF-8\"?><root attr=\"a>b &amp;\">Caf\u{00e9} \u{1f600} &amp;&lt;&gt;\r\n<!-- comment -->]]<![CDATA[raw\r\n&amp;]]</root>".replace("]]<![CDATA[raw\r\n&amp;]]</root>", "]]<![CDATA[raw\r\n&amp;]]></root>");
        for chunk_size in [1, 2, 3, 5, 13] {
            let mut reader = XmlReader::new(ChunkedReader {
                bytes: sample.as_bytes(),
                cursor: 0,
                chunk_size,
            });
            let XmlEvent::Start(root) = reader.next_event()? else {
                return Err(DocsightError::MalformedDocument {
                    message: "expected root start".to_owned(),
                });
            };
            assert_eq!(root.attr_local("attr"), Some("a>b &"));
            let mut text = String::new();
            loop {
                match reader.next_event()? {
                    XmlEvent::Text(chunk) => text.push_str(&chunk),
                    XmlEvent::End { .. } => break,
                    other => {
                        return Err(DocsightError::MalformedDocument {
                            message: format!("unexpected event {other:?}"),
                        });
                    }
                }
            }
            assert_eq!(text, "Caf\u{00e9} \u{1f600} &<>\n]]raw\n&amp;");
            assert!(matches!(reader.next_event()?, XmlEvent::Eof));
        }

        let long_len = 2 * 1024 * 1024 + 137;
        let long_xml = format!("<r>{}</r>", "x".repeat(long_len));
        let mut reader = XmlReader::new(ChunkedReader {
            bytes: long_xml.as_bytes(),
            cursor: 0,
            chunk_size: 16 * 1024,
        });
        assert!(matches!(reader.next_event()?, XmlEvent::Start(_)));
        let mut total = 0_usize;
        let mut chunks = 0_usize;
        loop {
            match reader.next_event()? {
                XmlEvent::Text(chunk) => {
                    total += chunk.len();
                    chunks += 1;
                }
                XmlEvent::End { .. } => break,
                _ => {
                    return Err(DocsightError::MalformedDocument {
                        message: "unexpected event in long text".to_owned(),
                    });
                }
            }
        }
        assert_eq!(total, long_len);
        assert!(chunks > 16);
        assert!(matches!(reader.next_event()?, XmlEvent::Eof));

        assert!(
            validate_xml_stream(ChunkedReader {
                bytes: b"<r>ab]]>cd</r>",
                cursor: 0,
                chunk_size: 1,
            })
            .is_err()
        );
        assert!(
            validate_xml_stream(ChunkedReader {
                bytes: b"<r>\xff</r>",
                cursor: 0,
                chunk_size: 1,
            })
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn enforces_depth_and_structural_token_boundaries() {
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

        let bad_entity = format!("<r>&{};</r>", "a".repeat(MAX_XML_TOKEN_BYTES + 1));
        assert!(matches!(
            validate_xml(&bad_entity),
            Err(DocsightError::ResourceLimit { resource, limit })
                if resource == "XML token bytes" && limit == MAX_XML_TOKEN_BYTES as u64
        ));

        assert!(matches!(
            validate_xml(r#"<w:123 xmlns:w="urn:w"/>"#),
            Err(DocsightError::MalformedDocument { .. })
        ));
    }
}
