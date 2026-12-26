use crate::xml_stream::{XmlEvent, XmlReader};
use docsight_core::{DocsightError, FontDeclaration};
use std::collections::BTreeMap;

const W_NS: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";

const A_NS: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";
const CUSTOM_PROPS_NS: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/custom-properties";

#[derive(Clone, Debug, Default)]
pub(crate) struct Theme {
    pub major_latin: Option<String>,
    pub major_ea: Option<String>,
    pub major_cs: Option<String>,
    pub minor_latin: Option<String>,
    pub minor_ea: Option<String>,
    pub minor_cs: Option<String>,
    pub colors: BTreeMap<String, u32>,
}

impl Theme {
    pub(crate) fn resolve_font(&self, reference: &str) -> Option<&str> {
        let value = match reference {
            "majorAscii" | "majorHAnsi" | "+mj-lt" => self.major_latin.as_deref(),
            "minorAscii" | "minorHAnsi" | "+mn-lt" => self.minor_latin.as_deref(),
            "majorEastAsia" | "+mj-ea" => self.major_ea.as_deref(),
            "minorEastAsia" | "+mn-ea" => self.minor_ea.as_deref(),
            "majorBidi" | "+mj-cs" => self.major_cs.as_deref(),
            "minorBidi" | "+mn-cs" => self.minor_cs.as_deref(),
            _ => None,
        };
        value.filter(|name| !name.is_empty())
    }

    pub(crate) fn resolve_color(
        &self,
        slot: &str,
        tint: Option<&str>,
        shade: Option<&str>,
    ) -> Option<u32> {
        let canonical = match slot {
            "dk1" | "dark1" | "tx1" | "text1" => "dk1",
            "lt1" | "light1" | "bg1" | "background1" => "lt1",
            "dk2" | "dark2" | "tx2" | "text2" => "dk2",
            "lt2" | "light2" | "bg2" | "background2" => "lt2",
            "hlink" | "hyperlink" => "hlink",
            "folHlink" | "followedHyperlink" => "folHlink",
            other => other,
        };
        let mut color = *self.colors.get(canonical)?;
        if let Some(hex) = tint
            && let Some(factor) = parse_byte_hex(hex)
        {
            color = apply_tint(color, factor);
        }
        if let Some(hex) = shade
            && let Some(factor) = parse_byte_hex(hex)
        {
            color = apply_shade(color, factor);
        }
        Some(color)
    }
}

fn parse_byte_hex(value: &str) -> Option<u32> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > 2 {
        return None;
    }
    u32::from_str_radix(trimmed, 16).ok()
}

fn apply_tint(argb: u32, factor: u32) -> u32 {
    let channel = |shift: u32| -> u32 {
        let c = (argb >> shift) & 0xFF;
        ((c * factor + 255 * (255 - factor) + 127) / 255).min(255)
    };
    0xFF00_0000 | (channel(16) << 16) | (channel(8) << 8) | channel(0)
}

fn apply_shade(argb: u32, factor: u32) -> u32 {
    let channel = |shift: u32| -> u32 {
        let c = (argb >> shift) & 0xFF;
        ((c * factor + 127) / 255).min(255)
    };
    0xFF00_0000 | (channel(16) << 16) | (channel(8) << 8) | channel(0)
}

fn parse_rgb_hex(value: &str) -> Option<u32> {
    let trimmed = value.trim();
    if trimmed.len() != 6 || !trimmed.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(trimmed, 16)
        .ok()
        .map(|rgb| rgb | 0xFF00_0000)
}

pub(crate) fn parse_theme(xml_opt: Option<&str>) -> Result<Theme, DocsightError> {
    let mut theme = Theme::default();
    let Some(xml) = xml_opt else {
        return Ok(theme);
    };
    let mut reader = XmlReader::new(xml);
    let mut stack: Vec<String> = Vec::new();
    let mut active_color_slot: Option<String> = None;
    let mut active_font_group: Option<&'static str> = None;
    loop {
        let (el, is_empty) = match reader.next_event()? {
            XmlEvent::Start(el) => (el, false),
            XmlEvent::Empty(el) => (el, true),
            XmlEvent::End { name, .. } => {
                if name.local == "majorFont" || name.local == "minorFont" {
                    active_font_group = None;
                }
                if active_color_slot.as_deref() == Some(name.local) {
                    active_color_slot = None;
                }
                stack.pop();
                continue;
            }
            XmlEvent::Text(_) => continue,
            XmlEvent::Eof => return Ok(theme),
        };
        let in_drawing_ns = el.name.namespace.as_deref() == Some(A_NS);
        let in_clr_scheme = stack.iter().any(|tag| tag == "clrScheme");
        let in_font_scheme = stack.iter().any(|tag| tag == "fontScheme");
        if in_drawing_ns && in_clr_scheme {
            if stack.last().map(String::as_str) == Some("clrScheme") {
                if !is_empty {
                    active_color_slot = Some(el.name.local.to_owned());
                }
            } else if let Some(slot) = active_color_slot.as_deref() {
                let raw_hex = match el.name.local {
                    "srgbClr" => el.attr_local("val"),
                    "sysClr" => el.attr_local("lastClr").or_else(|| el.attr_local("val")),
                    _ => None,
                };
                if let Some(rgb) = raw_hex.and_then(parse_rgb_hex) {
                    theme.colors.entry(slot.to_owned()).or_insert(rgb);
                }
            }
        } else if in_drawing_ns && in_font_scheme {
            match el.name.local {
                "majorFont" if !is_empty => active_font_group = Some("major"),
                "minorFont" if !is_empty => active_font_group = Some("minor"),
                "latin" | "ea" | "cs" => {
                    if let (Some(group), Some(typeface)) =
                        (active_font_group, el.attr_local("typeface"))
                    {
                        let trimmed = typeface.trim();
                        if !trimmed.is_empty() {
                            let target = match (group, el.name.local) {
                                ("major", "latin") => &mut theme.major_latin,
                                ("major", "ea") => &mut theme.major_ea,
                                ("major", "cs") => &mut theme.major_cs,
                                ("minor", "latin") => &mut theme.minor_latin,
                                ("minor", "ea") => &mut theme.minor_ea,
                                ("minor", "cs") => &mut theme.minor_cs,
                                _ => continue,
                            };
                            *target = Some(trimmed.to_owned());
                        }
                    }
                }
                _ => {}
            }
        }
        if !is_empty {
            stack.push(el.name.local.to_owned());
        }
    }
}

pub(crate) fn parse_custom_properties(
    xml_opt: Option<&str>,
) -> Result<BTreeMap<String, String>, DocsightError> {
    let mut properties = BTreeMap::new();
    let Some(xml) = xml_opt else {
        return Ok(properties);
    };
    let mut reader = XmlReader::new(xml);
    let mut depth = 0_usize;
    let mut current_name: Option<String> = None;
    let mut current_value = String::new();
    let mut capturing_value = false;
    loop {
        match reader.next_event()? {
            XmlEvent::Start(el) => {
                depth += 1;
                if depth == 2
                    && (el.has_name(CUSTOM_PROPS_NS, "property") || el.name.local == "property")
                {
                    current_name = el.attr_local("name").map(str::to_owned);
                    current_value.clear();
                    capturing_value = false;
                } else if depth == 3 && current_name.is_some() {
                    capturing_value = true;
                    current_value.clear();
                }
            }
            XmlEvent::Empty(_) => {}
            XmlEvent::Text(chunk) => {
                if capturing_value && depth == 3 {
                    current_value.push_str(&chunk);
                }
            }
            XmlEvent::End { name, .. } => {
                if depth == 3 && capturing_value {
                    capturing_value = false;
                }
                if depth == 2
                    && (name.has_name(CUSTOM_PROPS_NS, "property") || name.local == "property")
                    && let Some(prop_name) = current_name.take()
                {
                    let trimmed = current_value.trim();
                    if !prop_name.is_empty() && !trimmed.is_empty() {
                        properties.insert(prop_name, trimmed.to_owned());
                    }
                    current_value.clear();
                }
                depth = depth.saturating_sub(1);
            }
            XmlEvent::Eof => return Ok(properties),
        }
    }
}

pub(crate) fn parse_font_table(
    xml_opt: Option<&str>,
) -> Result<Vec<FontDeclaration>, DocsightError> {
    let mut fonts = Vec::new();
    let Some(xml) = xml_opt else {
        return Ok(fonts);
    };
    let mut reader = XmlReader::new(xml);
    let mut depth = 0_usize;
    let mut current: Option<FontDeclaration> = None;
    loop {
        let (el, is_empty) = match reader.next_event()? {
            XmlEvent::Start(el) => (el, false),
            XmlEvent::Empty(el) => (el, true),
            XmlEvent::End { name, .. } => {
                if depth == 2
                    && name.has_name(W_NS, "font")
                    && let Some(decl) = current.take()
                {
                    fonts.push(decl);
                }
                depth = depth.saturating_sub(1);
                continue;
            }
            XmlEvent::Text(_) => continue,
            XmlEvent::Eof => return Ok(fonts),
        };
        if !is_empty {
            depth += 1;
        }
        let effective_depth = if is_empty { depth + 1 } else { depth };
        if effective_depth == 2 && el.has_name(W_NS, "font") {
            if let Some(name) = el.attr_ns_or_local(W_NS, "name").map(str::trim)
                && !name.is_empty()
            {
                let decl = FontDeclaration {
                    name: name.to_owned(),
                    ..Default::default()
                };
                if is_empty {
                    fonts.push(decl);
                } else {
                    current = Some(decl);
                }
            }
        } else if effective_depth == 3
            && let Some(decl) = current.as_mut()
            && el.name.namespace.as_deref() == Some(W_NS)
        {
            let value = el
                .attr_ns_or_local(W_NS, "val")
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned);
            match el.name.local {
                "altName" => decl.alt_name = value,
                "panose1" => decl.panose1 = value,
                "charset" => decl.charset = value,
                "family" => decl.family = value,
                "pitch" => decl.pitch = value,
                _ => {}
            }
        }
    }
}
