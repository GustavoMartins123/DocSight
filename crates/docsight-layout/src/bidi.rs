use docsight_core::FontDeclaration;
use docsight_fonts::FontBook;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BidiClass {
    L,
    R,
    En,
    N,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct BidiRun {
    pub char_start: usize,
    pub char_end: usize,
    pub level: u8,
    pub rtl: bool,
}

pub(crate) fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{3040}'..='\u{30FF}'
            | '\u{31F0}'..='\u{31FF}'
            | '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{AC00}'..='\u{D7AF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{FF66}'..='\u{FF9F}'
            | '\u{20000}'..='\u{2FA1F}'
    )
}

pub(crate) fn is_indic_char(ch: char) -> bool {
    matches!(ch, '\u{0900}'..='\u{0DFF}')
}

pub(crate) fn is_rtl_char(ch: char) -> bool {
    if matches!(ch, '\u{0660}'..='\u{0669}' | '\u{06F0}'..='\u{06F9}') {
        return false;
    }
    matches!(
        ch,
        '\u{0590}'..='\u{05FF}'
            | '\u{0600}'..='\u{06FF}'
            | '\u{0700}'..='\u{074F}'
            | '\u{0750}'..='\u{077F}'
            | '\u{0780}'..='\u{07BF}'
            | '\u{08A0}'..='\u{08FF}'
            | '\u{FB1D}'..='\u{FDFF}'
            | '\u{FE70}'..='\u{FEFF}'
    )
}

fn is_non_breaking(ch: char) -> bool {
    matches!(
        ch,
        '\u{00A0}' | '\u{2011}' | '\u{202F}' | '\u{2060}' | '\u{FEFF}'
    )
}

fn is_no_break_before(ch: char) -> bool {
    matches!(
        ch,
        ')' | ']'
            | '}'
            | ','
            | '.'
            | ';'
            | ':'
            | '!'
            | '?'
            | '\u{3002}'
            | '\u{3001}'
            | '\u{FF0C}'
            | '\u{FF0E}'
            | '\u{FF01}'
            | '\u{FF1F}'
            | '\u{FF09}'
            | '\u{3011}'
            | '\u{300D}'
            | '\u{300F}'
            | '\u{30FC}'
    )
}

fn is_no_break_after(ch: char) -> bool {
    matches!(
        ch,
        '(' | '[' | '{' | '\u{FF08}' | '\u{3010}' | '\u{300C}' | '\u{300E}'
    )
}

pub(crate) fn can_break_after(prev: char, next: char) -> bool {
    if is_non_breaking(prev) || is_non_breaking(next) {
        return false;
    }
    if prev == '\u{200B}' || prev == '\u{00AD}' {
        return true;
    }
    if prev.is_whitespace() {
        return true;
    }
    if is_no_break_after(prev) || is_no_break_before(next) {
        return false;
    }
    if matches!(prev, '-' | '\u{2010}' | '\u{2013}' | '\u{2014}') {
        return !next.is_ascii_digit() && !next.is_whitespace();
    }
    is_cjk_char(prev) || is_cjk_char(next)
}

pub(crate) fn char_bidi_class(ch: char) -> BidiClass {
    if ch.is_ascii_digit() || matches!(ch, '\u{0660}'..='\u{0669}' | '\u{06F0}'..='\u{06F9}') {
        BidiClass::En
    } else if is_rtl_char(ch) {
        BidiClass::R
    } else if ch.is_alphabetic() {
        BidiClass::L
    } else {
        BidiClass::N
    }
}

pub(crate) fn paragraph_base_rtl(text: &str) -> bool {
    for ch in text.chars() {
        match char_bidi_class(ch) {
            BidiClass::R => return true,
            BidiClass::L => return false,
            BidiClass::En | BidiClass::N => {}
        }
    }
    false
}

pub(crate) fn line_has_rtl(text: &str) -> bool {
    text.chars().any(is_rtl_char)
}

#[derive(Default)]
pub(crate) struct BidiScratch {
    classes: Vec<BidiClass>,
    weak: Vec<BidiClass>,
    resolved: Vec<BidiClass>,
    levels: Vec<u8>,
}

#[cfg(test)]
pub(crate) fn resolve_bidi_runs(text: &str, base_rtl: bool) -> Vec<BidiRun> {
    let mut scratch = BidiScratch::default();
    let mut runs = Vec::new();
    resolve_bidi_runs_into(text, base_rtl, &mut scratch, &mut runs);
    runs
}

pub(crate) fn resolve_bidi_runs_into(
    text: &str,
    base_rtl: bool,
    scratch: &mut BidiScratch,
    runs: &mut Vec<BidiRun>,
) {
    runs.clear();
    scratch.classes.clear();
    scratch.classes.extend(text.chars().map(char_bidi_class));
    if scratch.classes.is_empty() {
        return;
    }
    let base_class = if base_rtl { BidiClass::R } else { BidiClass::L };
    scratch.weak.clear();
    scratch.weak.extend_from_slice(&scratch.classes);
    let mut last_strong = base_class;
    for (index, class) in scratch.weak.iter_mut().enumerate() {
        match scratch.classes[index] {
            BidiClass::L | BidiClass::R => {
                last_strong = scratch.classes[index];
            }
            BidiClass::En => {
                if last_strong == BidiClass::L {
                    *class = BidiClass::L;
                }
            }
            BidiClass::N => {}
        }
    }
    let n1_strong = |class: BidiClass| -> Option<BidiClass> {
        match class {
            BidiClass::L => Some(BidiClass::L),
            BidiClass::R | BidiClass::En => Some(BidiClass::R),
            BidiClass::N => None,
        }
    };
    scratch.resolved.clear();
    scratch.resolved.extend_from_slice(&scratch.weak);
    let mut prev_n1 = base_class;
    for (index, class) in scratch.resolved.iter_mut().enumerate() {
        if let Some(strong) = n1_strong(scratch.weak[index]) {
            prev_n1 = strong;
        } else {
            let next_n1 = scratch.weak[index + 1..]
                .iter()
                .copied()
                .find_map(n1_strong)
                .unwrap_or(base_class);
            *class = if prev_n1 == next_n1 {
                prev_n1
            } else {
                base_class
            };
        }
    }

    let base_level = u8::from(base_rtl);
    scratch.levels.clear();
    scratch
        .levels
        .extend(scratch.resolved.iter().map(|class| match class {
            BidiClass::L => {
                if base_level.is_multiple_of(2) {
                    base_level
                } else {
                    base_level + 1
                }
            }
            BidiClass::R => {
                if base_level.is_multiple_of(2) {
                    base_level + 1
                } else {
                    base_level
                }
            }
            BidiClass::En => 2,
            BidiClass::N => base_level,
        }));

    let mut start = 0_usize;
    for index in 1..=scratch.levels.len() {
        if index == scratch.levels.len() || scratch.levels[index] != scratch.levels[start] {
            let level = scratch.levels[start];
            runs.push(BidiRun {
                char_start: start,
                char_end: index,
                level,
                rtl: !level.is_multiple_of(2),
            });
            start = index;
        }
    }

    let max_level = runs.iter().map(|run| run.level).max().unwrap_or(0);
    let min_odd = runs
        .iter()
        .map(|run| run.level)
        .filter(|level| !level.is_multiple_of(2))
        .min();
    if let Some(min_odd) = min_odd {
        let mut level = max_level;
        while level >= min_odd {
            let mut idx = 0_usize;
            while idx < runs.len() {
                if runs[idx].level >= level {
                    let mut end = idx + 1;
                    while end < runs.len() && runs[end].level >= level {
                        end += 1;
                    }
                    runs[idx..end].reverse();
                    idx = end;
                } else {
                    idx += 1;
                }
            }
            if level == 0 {
                break;
            }
            level -= 1;
        }
    }
}

pub(crate) fn select_script_font<'a>(
    text: &str,
    base_family: &'a str,
    ea_family: Option<&'a str>,
    cs_family: Option<&'a str>,
    bold: bool,
    italic: bool,
    fonts: &FontBook,
) -> &'a str {
    if text.chars().any(is_cjk_char)
        && let Some(ea) = ea_family
        && fonts.has_exact_family(ea, bold, italic)
    {
        return ea;
    }
    if text.chars().any(|ch| is_rtl_char(ch) || is_indic_char(ch))
        && let Some(cs) = cs_family
        && fonts.has_exact_family(cs, bold, italic)
    {
        return cs;
    }
    base_family
}

pub(crate) fn resolve_font_with_alt<'a>(
    requested: &'a str,
    font_table: &'a [FontDeclaration],
    bold: bool,
    italic: bool,
    fonts: &FontBook,
) -> (&'a str, Option<(&'a str, &'a str)>) {
    if fonts.has_exact_family(requested, bold, italic) {
        return (requested, None);
    }
    for decl in font_table {
        if decl.name.eq_ignore_ascii_case(requested)
            && let Some(alt) = decl.alt_name.as_deref()
            && fonts.has_exact_family(alt, bold, italic)
        {
            return (alt, Some((requested, alt)));
        }
    }
    (requested, None)
}

pub(crate) fn highlight_color_argb(name: &str) -> Option<u32> {
    match name.to_ascii_lowercase().as_str() {
        "yellow" => Some(0xFFFF_FF00),
        "green" => Some(0xFF00_FF00),
        "cyan" => Some(0xFF00_FFFF),
        "magenta" => Some(0xFFFF_00FF),
        "blue" => Some(0xFF00_00FF),
        "red" => Some(0xFFFF_0000),
        "darkblue" => Some(0xFF00_008B),
        "darkcyan" => Some(0xFF00_8B8B),
        "darkgreen" => Some(0xFF00_6400),
        "darkmagenta" => Some(0xFF8B_008B),
        "darkred" => Some(0xFF8B_0000),
        "darkyellow" => Some(0xFF80_8000),
        "darkgray" => Some(0xFFA9_A9A9),
        "lightgray" => Some(0xFFD3_D3D3),
        "black" => Some(0xFF00_0000),
        "white" => Some(0xFFFF_FFFF),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uax14_rules_cover_cjk_hyphens_punctuation_and_non_breaking() {
        assert!(can_break_after('日', '本'));
        assert!(can_break_after('한', '글'));
        assert!(can_break_after('あ', 'い'));
        assert!(can_break_after('-', 'c'));
        assert!(can_break_after('\u{2013}', 'w'));
        assert!(can_break_after('\u{00AD}', 'x'));
        assert!(can_break_after('\u{200B}', 'x'));
        assert!(!can_break_after('-', '5'));
        assert!(!can_break_after('\u{00A0}', 'x'));
        assert!(!can_break_after('x', '\u{00A0}'));
        assert!(!can_break_after('\u{2011}', 'x'));
        assert!(!can_break_after('日', '。'));
        assert!(!can_break_after('「', '日'));
    }

    #[test]
    fn bidi_reordering_handles_mixed_ltr_rtl_and_digits() {
        let mixed = "abc שלום 123 def";
        assert!(!paragraph_base_rtl(mixed));
        assert!(line_has_rtl(mixed));
        let chars: Vec<char> = mixed.chars().collect();
        let runs = resolve_bidi_runs(mixed, false);
        let texts: Vec<String> = runs
            .iter()
            .map(|r| chars[r.char_start..r.char_end].iter().collect())
            .collect();
        assert_eq!(texts, vec!["abc ", "123", "שלום ", " def"]);
        let visual: String = runs
            .iter()
            .flat_map(|r| {
                let seg: Vec<char> = chars[r.char_start..r.char_end].to_vec();
                if r.rtl {
                    seg.into_iter().rev().collect::<Vec<_>>()
                } else {
                    seg
                }
            })
            .collect();
        assert_eq!(visual, "abc 123 םולש def");

        assert_eq!(char_bidi_class('\u{0661}'), BidiClass::En);
        assert_eq!(char_bidi_class('\u{06F2}'), BidiClass::En);
        assert!(!is_rtl_char('\u{0661}'));
        assert!(!is_rtl_char('\u{06F2}'));
        assert!(!line_has_rtl("\u{0661}\u{0662}\u{0663}"));
        assert!(is_indic_char('\u{0915}'));

        let ltr_in_rtl = "abc 123 def";
        let ltr_runs = resolve_bidi_runs(ltr_in_rtl, true);
        let ltr_chars: Vec<char> = ltr_in_rtl.chars().collect();
        let ltr_texts: Vec<String> = ltr_runs
            .iter()
            .map(|r| ltr_chars[r.char_start..r.char_end].iter().collect())
            .collect();
        assert_eq!(ltr_texts, vec!["abc 123 def"]);

        let rtl_base = "שלום 123";
        assert!(paragraph_base_rtl(rtl_base));
        let rtl_runs = resolve_bidi_runs(rtl_base, true);
        let rtl_chars: Vec<char> = rtl_base.chars().collect();
        let rtl_texts: Vec<String> = rtl_runs
            .iter()
            .map(|r| rtl_chars[r.char_start..r.char_end].iter().collect())
            .collect();
        assert_eq!(rtl_texts, vec!["123", "שלום "]);

        let rtl_arabic_digits = "שלום \u{0661}\u{0662}\u{0663}";
        let ad_chars: Vec<char> = rtl_arabic_digits.chars().collect();
        let ad_runs = resolve_bidi_runs(rtl_arabic_digits, true);
        let ad_texts: Vec<String> = ad_runs
            .iter()
            .map(|r| ad_chars[r.char_start..r.char_end].iter().collect())
            .collect();
        assert_eq!(ad_texts, vec!["\u{0661}\u{0662}\u{0663}", "שלום "]);
    }

    #[test]
    fn script_font_routing_selects_loaded_ea_and_cs_families()
    -> Result<(), docsight_core::DocsightError> {
        let book = FontBook::normalized()?;
        assert_eq!(
            select_script_font(
                "日本語",
                "Liberation Sans",
                Some("Liberation Serif"),
                None,
                false,
                false,
                &book
            ),
            "Liberation Serif"
        );
        assert_eq!(
            select_script_font(
                "שלום",
                "Liberation Sans",
                None,
                Some("Liberation Mono"),
                false,
                false,
                &book
            ),
            "Liberation Mono"
        );
        assert_eq!(
            select_script_font(
                "日本語",
                "Liberation Sans",
                Some("Uninstalled EA Font"),
                None,
                false,
                false,
                &book
            ),
            "Liberation Sans"
        );
        assert_eq!(
            select_script_font(
                "नमस्ते",
                "Liberation Sans",
                None,
                Some("Liberation Mono"),
                false,
                false,
                &book
            ),
            "Liberation Mono"
        );
        let table = vec![FontDeclaration {
            name: "Missing Primary".to_owned(),
            alt_name: Some("Liberation Serif".to_owned()),
            ..Default::default()
        }];
        assert_eq!(
            resolve_font_with_alt("Missing Primary", &table, false, false, &book),
            (
                "Liberation Serif",
                Some(("Missing Primary", "Liberation Serif"))
            )
        );
        Ok(())
    }
}
