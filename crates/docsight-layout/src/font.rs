use docsight_core::DocsightError;
use docsight_fonts::{DEFAULT_FAMILY, FontBook, FontFace};

pub fn font_fingerprint() -> Result<String, DocsightError> {
    Ok(FontBook::normalized()?.fingerprint())
}

pub fn char_width(character: char, size_pt: f32) -> Result<f32, DocsightError> {
    text_width(&character.to_string(), size_pt)
}

pub fn text_width(text: &str, size_pt: f32) -> Result<f32, DocsightError> {
    Ok(FontBook::normalized()?
        .resolve(DEFAULT_FAMILY, false, false)?
        .shape(text, size_pt)?
        .width)
}

#[derive(Clone, Debug, PartialEq)]
pub struct WrappedLine {
    pub text: String,
    pub start_char: usize,
}

pub fn wrap_text(text: &str, size_pt: f32, max_width: f32) -> Result<Vec<String>, DocsightError> {
    Ok(wrap_text_indexed(text, size_pt, max_width, max_width)?
        .into_iter()
        .map(|line| line.text)
        .collect())
}

pub fn wrap_text_indexed(
    text: &str,
    size_pt: f32,
    first_width: f32,
    width: f32,
) -> Result<Vec<WrappedLine>, DocsightError> {
    let face = FontBook::normalized()?.resolve(DEFAULT_FAMILY, false, false)?;
    wrap_with_face(text, size_pt, first_width, width, &face)
}

#[derive(Default)]
pub(crate) struct WrapScratch {
    characters: Vec<char>,
    offsets: Vec<usize>,
    advances: Vec<f32>,
}

pub(crate) fn wrap_with_face(
    text: &str,
    size: f32,
    first_width: f32,
    width: f32,
    face: &FontFace,
) -> Result<Vec<WrappedLine>, DocsightError> {
    let mut scratch = WrapScratch::default();
    wrap_with_face_scratch(text, size, first_width, width, face, &mut scratch)
}

pub(crate) fn wrap_with_face_scratch(
    text: &str,
    size: f32,
    first_width: f32,
    width: f32,
    face: &FontFace,
    scratch: &mut WrapScratch,
) -> Result<Vec<WrappedLine>, DocsightError> {
    if !width.is_finite() || width <= 0.0 || !first_width.is_finite() || first_width <= 0.0 {
        return Err(DocsightError::MalformedDocument {
            message: "text line widths must be finite and positive".to_owned(),
        });
    }
    let session = face.shaping_session()?;
    let mut lines = Vec::new();
    let mut char_start = 0;
    for segment in text.split('\n') {
        populate_segment_advances(segment, size, &session, scratch)?;
        let mut start = 0;
        if scratch.characters.is_empty() {
            lines.push(WrappedLine {
                text: String::new(),
                start_char: char_start,
            });
        }
        while start < scratch.characters.len() {
            let limit = if lines.is_empty() { first_width } else { width };
            let end = next_wrap_end(start, limit, scratch);
            lines.push(WrappedLine {
                text: scratch.characters[start..end].iter().collect(),
                start_char: char_start + start,
            });
            start = end;
        }
        char_start += scratch.characters.len() + 1;
    }
    Ok(lines)
}

pub(crate) fn wrap_line_count_with_face(
    text: &str,
    size: f32,
    first_width: f32,
    width: f32,
    face: &FontFace,
    scratch: &mut WrapScratch,
) -> Result<usize, DocsightError> {
    if !width.is_finite() || width <= 0.0 || !first_width.is_finite() || first_width <= 0.0 {
        return Err(DocsightError::MalformedDocument {
            message: "text line widths must be finite and positive".to_owned(),
        });
    }
    let session = face.shaping_session()?;
    let mut count = 0_usize;
    for segment in text.split('\n') {
        populate_segment_advances(segment, size, &session, scratch)?;
        if scratch.characters.is_empty() {
            count += 1;
            continue;
        }
        let mut start = 0;
        while start < scratch.characters.len() {
            let limit = if count == 0 { first_width } else { width };
            start = next_wrap_end(start, limit, scratch);
            count += 1;
        }
    }
    Ok(count)
}

fn populate_segment_advances(
    segment: &str,
    size: f32,
    session: &docsight_fonts::ShapingSession<'_>,
    scratch: &mut WrapScratch,
) -> Result<(), DocsightError> {
    scratch.characters.clear();
    scratch.offsets.clear();
    for (offset, ch) in segment.char_indices() {
        scratch.offsets.push(offset);
        scratch.characters.push(ch);
    }
    scratch.advances.clear();
    scratch.advances.resize(scratch.characters.len(), 0.0);
    for glyph in session.shape_cached(segment, size)?.glyphs.iter() {
        let index = scratch
            .offsets
            .partition_point(|offset| *offset <= glyph.cluster as usize)
            .saturating_sub(1);
        if let Some(advance) = scratch.advances.get_mut(index) {
            *advance += glyph.advance;
        }
    }
    Ok(())
}

fn next_wrap_end(start: usize, limit: f32, scratch: &WrapScratch) -> usize {
    let mut end = start;
    let mut last_break = None;
    let mut measured_width = 0.0;
    while end < scratch.characters.len() {
        if measured_width + scratch.advances[end] > limit && end > start {
            break;
        }
        measured_width += scratch.advances[end];
        end += 1;
        if end < scratch.characters.len()
            && crate::bidi::can_break_after(scratch.characters[end - 1], scratch.characters[end])
        {
            last_break = Some(end);
        }
    }
    if end < scratch.characters.len()
        && let Some(boundary) = last_break
    {
        end = boundary;
    }
    end
}
