use super::engine::{Geometry, RenderSummary, Structure, TextSummary, render_covers_page};
use crate::tooling::common::{Result, ToolError, require};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TextSimilarity {
    pub exact_match: bool,
    pub token_jaccard: f64,
    pub bigram_dice: f64,
    pub combined_similarity: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RenderPixelComparison {
    pub dimensions_match: bool,
    pub expected_width_px: u32,
    pub expected_height_px: u32,
    pub actual_width_px: u32,
    pub actual_height_px: u32,
    pub total_pixels: u64,
    pub mismatched_pixels: u64,
    pub max_channel_delta: u8,
    pub mean_abs_error: f64,
    pub pixel_match_ratio: f64,
    pub within_tolerance: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PageObservation {
    pub geometry: Geometry,
    pub render: RenderSummary,
    #[serde(skip)]
    pub png_bytes: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MultiPageObservation {
    pub structure: Structure,
    pub text: TextSummary,
    pub canonical_text: String,
    pub diagnostics: Vec<String>,
    pub pages: Vec<PageObservation>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct GradedThresholds {
    pub min_text_similarity: f64,
    pub geometry_tolerance_pt: f64,
    pub channel_tolerance: u8,
    pub min_pixel_match_ratio: f64,
}

impl Default for GradedThresholds {
    fn default() -> Self {
        Self {
            min_text_similarity: 0.95,
            geometry_tolerance_pt: 0.01,
            channel_tolerance: 2,
            min_pixel_match_ratio: 0.999,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PageGradedOutcome {
    pub page: u32,
    pub geometry_passed: bool,
    pub render_covers_page: bool,
    pub render: Option<RenderPixelComparison>,
    pub passed: bool,
    pub detail: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct GradedAssessment {
    pub text: TextSimilarity,
    pub text_passed: bool,
    pub pages_measured: u64,
    pub pages_geometry_passed: u64,
    pub pages_render_passed: u64,
    pub min_pixel_match_ratio: f64,
    pub worst_channel_delta: u8,
    pub pages: Vec<PageGradedOutcome>,
    pub passed: bool,
}

fn normalize_for_similarity(input: &str) -> String {
    let mut normalized = String::with_capacity(input.len());
    for word in input.split_whitespace() {
        if !normalized.is_empty() {
            normalized.push(' ');
        }
        normalized.push_str(&word.to_lowercase());
    }
    normalized
}

fn multiset_jaccard(left: &BTreeMap<&str, u64>, right: &BTreeMap<&str, u64>) -> Result<f64> {
    if left.is_empty() && right.is_empty() {
        return Ok(1.0);
    }
    if left.is_empty() || right.is_empty() {
        return Ok(0.0);
    }
    let mut intersection = 0_u64;
    let mut union = 0_u64;
    for (token, &left_count) in left {
        let right_count = right.get(token).copied().unwrap_or(0);
        intersection = intersection
            .checked_add(left_count.min(right_count))
            .ok_or_else(|| ToolError::new("QUALITY_OVERFLOW", "Token intersection overflow"))?;
        union = union
            .checked_add(left_count.max(right_count))
            .ok_or_else(|| ToolError::new("QUALITY_OVERFLOW", "Token union overflow"))?;
    }
    for (token, &right_count) in right {
        if !left.contains_key(token) {
            union = union
                .checked_add(right_count)
                .ok_or_else(|| ToolError::new("QUALITY_OVERFLOW", "Token union overflow"))?;
        }
    }
    if union == 0 {
        Ok(1.0)
    } else {
        Ok(intersection as f64 / union as f64)
    }
}

struct BigramHistogram {
    counts: BTreeMap<(char, char), u64>,
    total: u64,
}

fn char_bigram_counts(input: &str) -> Result<BigramHistogram> {
    let mut counts: BTreeMap<(char, char), u64> = BTreeMap::new();
    let mut total = 0_u64;
    let mut chars = input.chars();
    let Some(mut prev) = chars.next() else {
        return Ok(BigramHistogram { counts, total: 0 });
    };
    for next in chars {
        let entry = counts.entry((prev, next)).or_insert(0);
        *entry = entry
            .checked_add(1)
            .ok_or_else(|| ToolError::new("QUALITY_OVERFLOW", "Bigram frequency overflow"))?;
        total = total
            .checked_add(1)
            .ok_or_else(|| ToolError::new("QUALITY_OVERFLOW", "Bigram total overflow"))?;
        prev = next;
    }
    Ok(BigramHistogram { counts, total })
}

fn bigram_dice(left: &str, right: &str) -> Result<f64> {
    let left_hist = char_bigram_counts(left)?;
    let right_hist = char_bigram_counts(right)?;
    if left_hist.total == 0 || right_hist.total == 0 {
        return Ok(0.0);
    }
    let mut overlap = 0_u64;
    for (bigram, &left_count) in &left_hist.counts {
        if let Some(&right_count) = right_hist.counts.get(bigram) {
            overlap = overlap
                .checked_add(left_count.min(right_count))
                .ok_or_else(|| ToolError::new("QUALITY_OVERFLOW", "Bigram overlap overflow"))?;
        }
    }
    let denom = left_hist
        .total
        .checked_add(right_hist.total)
        .ok_or_else(|| ToolError::new("QUALITY_OVERFLOW", "Bigram denominator overflow"))?;
    Ok((2.0 * overlap as f64) / (denom as f64))
}

pub fn compare_text_similarity(expected: &str, observed: &str) -> Result<TextSimilarity> {
    let norm_expected = normalize_for_similarity(expected);
    let norm_observed = normalize_for_similarity(observed);
    if norm_expected == norm_observed {
        return Ok(TextSimilarity {
            exact_match: true,
            token_jaccard: 1.0,
            bigram_dice: 1.0,
            combined_similarity: 1.0,
        });
    }
    let mut left_tokens: BTreeMap<&str, u64> = BTreeMap::new();
    for token in norm_expected.split(' ').filter(|token| !token.is_empty()) {
        let entry = left_tokens.entry(token).or_insert(0);
        *entry = entry
            .checked_add(1)
            .ok_or_else(|| ToolError::new("QUALITY_OVERFLOW", "Token count overflow"))?;
    }
    let mut right_tokens: BTreeMap<&str, u64> = BTreeMap::new();
    for token in norm_observed.split(' ').filter(|token| !token.is_empty()) {
        let entry = right_tokens.entry(token).or_insert(0);
        *entry = entry
            .checked_add(1)
            .ok_or_else(|| ToolError::new("QUALITY_OVERFLOW", "Token count overflow"))?;
    }
    let token_jaccard = multiset_jaccard(&left_tokens, &right_tokens)?;
    let bigram_dice = bigram_dice(&norm_expected, &norm_observed)?;
    Ok(TextSimilarity {
        exact_match: false,
        token_jaccard,
        bigram_dice,
        combined_similarity: (0.5 * token_jaccard + 0.5 * bigram_dice).clamp(0.0, 1.0),
    })
}

pub fn compare_rendered_png(
    expected_png: &[u8],
    actual_png: &[u8],
    channel_tolerance: u8,
    min_pixel_match_ratio: f64,
) -> Result<RenderPixelComparison> {
    require(
        min_pixel_match_ratio.is_finite() && (0.0..=1.0).contains(&min_pixel_match_ratio),
        "QUALITY_INVALID_THRESHOLD",
        "Pixel match ratio threshold must be finite and within [0.0, 1.0]",
    )?;
    let expected = docsight_core::decode_png(expected_png)
        .map_err(|_| ToolError::new("QUALITY_INVALID_PNG", "Expected render PNG is invalid"))?;
    let actual = docsight_core::decode_png(actual_png)
        .map_err(|_| ToolError::new("QUALITY_INVALID_PNG", "Observed render PNG is invalid"))?;
    let total_pixels = u64::from(expected.width)
        .checked_mul(u64::from(expected.height))
        .ok_or_else(|| ToolError::new("QUALITY_OVERFLOW", "Rendered pixel count overflow"))?;
    if expected.width != actual.width || expected.height != actual.height {
        return Ok(RenderPixelComparison {
            dimensions_match: false,
            expected_width_px: expected.width,
            expected_height_px: expected.height,
            actual_width_px: actual.width,
            actual_height_px: actual.height,
            total_pixels,
            mismatched_pixels: total_pixels,
            max_channel_delta: u8::MAX,
            mean_abs_error: 255.0,
            pixel_match_ratio: 0.0,
            within_tolerance: false,
        });
    }
    let mut mismatched_pixels = 0_u64;
    let mut max_channel_delta = 0_u8;
    let mut total_abs_delta = 0_u128;
    for (exp_px, act_px) in expected
        .rgba
        .chunks_exact(4)
        .zip(actual.rgba.chunks_exact(4))
    {
        let mut px_max = 0_u8;
        for channel in 0..4 {
            let delta = exp_px[channel].abs_diff(act_px[channel]);
            px_max = px_max.max(delta);
            total_abs_delta = total_abs_delta
                .checked_add(u128::from(delta))
                .ok_or_else(|| ToolError::new("QUALITY_OVERFLOW", "Channel delta sum overflow"))?;
        }
        max_channel_delta = max_channel_delta.max(px_max);
        if px_max > channel_tolerance {
            mismatched_pixels = mismatched_pixels
                .checked_add(1)
                .ok_or_else(|| ToolError::new("QUALITY_OVERFLOW", "Mismatched pixel overflow"))?;
        }
    }
    let channel_samples = u128::from(total_pixels)
        .checked_mul(4)
        .ok_or_else(|| ToolError::new("QUALITY_OVERFLOW", "Channel sample count overflow"))?;
    let mean_abs_error = if channel_samples == 0 {
        0.0
    } else {
        total_abs_delta as f64 / channel_samples as f64
    };
    let matching_pixels = total_pixels
        .checked_sub(mismatched_pixels)
        .ok_or_else(|| ToolError::new("QUALITY_OVERFLOW", "Mismatched pixels exceeded total"))?;
    let pixel_match_ratio = if total_pixels == 0 {
        1.0
    } else {
        matching_pixels as f64 / total_pixels as f64
    };
    let within_tolerance = pixel_match_ratio >= min_pixel_match_ratio;
    Ok(RenderPixelComparison {
        dimensions_match: true,
        expected_width_px: expected.width,
        expected_height_px: expected.height,
        actual_width_px: actual.width,
        actual_height_px: actual.height,
        total_pixels,
        mismatched_pixels,
        max_channel_delta,
        mean_abs_error,
        pixel_match_ratio,
        within_tolerance,
    })
}

pub fn validate_graded_thresholds(thresholds: &GradedThresholds) -> Result<()> {
    require(
        thresholds.min_text_similarity.is_finite()
            && (0.0..=1.0).contains(&thresholds.min_text_similarity)
            && thresholds.geometry_tolerance_pt.is_finite()
            && thresholds.geometry_tolerance_pt >= 0.0
            && thresholds.min_pixel_match_ratio.is_finite()
            && (0.0..=1.0).contains(&thresholds.min_pixel_match_ratio),
        "QUALITY_INVALID_THRESHOLD",
        "Graded quality thresholds must be finite and within valid bounds",
    )
}

pub fn grade_page_pair(
    page_num: u32,
    exp: &PageObservation,
    obs: &PageObservation,
    thresholds: &GradedThresholds,
) -> Result<PageGradedOutcome> {
    validate_graded_thresholds(thresholds)?;
    let mut detail = Vec::new();
    let width_ok =
        (exp.geometry.width_pt - obs.geometry.width_pt).abs() <= thresholds.geometry_tolerance_pt;
    let height_ok =
        (exp.geometry.height_pt - obs.geometry.height_pt).abs() <= thresholds.geometry_tolerance_pt;
    let spans_ok = exp.geometry.spans == obs.geometry.spans;
    if !width_ok {
        detail.push(format!(
            "page:{page_num}:width_pt:{:.3}->{:.3}",
            exp.geometry.width_pt, obs.geometry.width_pt
        ));
    }
    if !height_ok {
        detail.push(format!(
            "page:{page_num}:height_pt:{:.3}->{:.3}",
            exp.geometry.height_pt, obs.geometry.height_pt
        ));
    }
    if !spans_ok {
        detail.push(format!(
            "page:{page_num}:spans:{}->{}",
            exp.geometry.spans, obs.geometry.spans
        ));
    }
    let geometry_passed = width_ok && height_ok && spans_ok;
    let covers = render_covers_page(&obs.render, &obs.geometry);
    if !covers {
        detail.push(format!("page:{page_num}:render_geometry_mismatch"));
    }
    let comparison = compare_rendered_png(
        &exp.png_bytes,
        &obs.png_bytes,
        thresholds.channel_tolerance,
        thresholds.min_pixel_match_ratio,
    )?;
    if !comparison.within_tolerance {
        detail.push(format!(
            "page:{page_num}:render_pixel_ratio:{:.6}",
            comparison.pixel_match_ratio
        ));
    }
    let passed = geometry_passed && covers && comparison.within_tolerance;
    Ok(PageGradedOutcome {
        page: page_num,
        geometry_passed,
        render_covers_page: covers,
        render: Some(comparison),
        passed,
        detail,
    })
}

pub fn aggregate_graded_assessment(
    expected_text: &str,
    observed_text: &str,
    pages: Vec<PageGradedOutcome>,
    thresholds: &GradedThresholds,
) -> Result<GradedAssessment> {
    validate_graded_thresholds(thresholds)?;
    let text = compare_text_similarity(expected_text, observed_text)?;
    let text_passed = text.combined_similarity >= thresholds.min_text_similarity;
    let mut pages_geometry_passed = 0_u64;
    let mut pages_render_passed = 0_u64;
    let mut min_pixel_match_ratio = 1.0_f64;
    let mut worst_channel_delta = 0_u8;
    for outcome in &pages {
        if outcome.geometry_passed {
            pages_geometry_passed = pages_geometry_passed
                .checked_add(1)
                .ok_or_else(|| ToolError::new("QUALITY_OVERFLOW", "Page counter overflow"))?;
        }
        match &outcome.render {
            Some(comparison) => {
                min_pixel_match_ratio = min_pixel_match_ratio.min(comparison.pixel_match_ratio);
                worst_channel_delta = worst_channel_delta.max(comparison.max_channel_delta);
                if comparison.within_tolerance && outcome.render_covers_page {
                    pages_render_passed = pages_render_passed.checked_add(1).ok_or_else(|| {
                        ToolError::new("QUALITY_OVERFLOW", "Page render counter overflow")
                    })?;
                }
            }
            None => {
                min_pixel_match_ratio = 0.0;
                worst_channel_delta = u8::MAX;
            }
        }
    }
    let pages_measured = u64::try_from(pages.len())
        .map_err(|_| ToolError::new("QUALITY_OVERFLOW", "Page count exceeds u64"))?;
    let passed = text_passed && pages_measured > 0 && pages.iter().all(|outcome| outcome.passed);
    Ok(GradedAssessment {
        text,
        text_passed,
        pages_measured,
        pages_geometry_passed,
        pages_render_passed,
        min_pixel_match_ratio,
        worst_channel_delta,
        pages,
        passed,
    })
}

pub fn grade_multi_page(
    expected: &MultiPageObservation,
    observed: &MultiPageObservation,
    thresholds: &GradedThresholds,
) -> Result<GradedAssessment> {
    validate_graded_thresholds(thresholds)?;
    let expected_by_page: BTreeMap<u32, &PageObservation> = expected
        .pages
        .iter()
        .map(|page| (page.geometry.page, page))
        .collect();
    let observed_by_page: BTreeMap<u32, &PageObservation> = observed
        .pages
        .iter()
        .map(|page| (page.geometry.page, page))
        .collect();
    let mut all_page_numbers: Vec<u32> = expected_by_page
        .keys()
        .chain(observed_by_page.keys())
        .copied()
        .collect();
    all_page_numbers.sort_unstable();
    all_page_numbers.dedup();

    let mut pages = Vec::with_capacity(all_page_numbers.len());
    for page_num in all_page_numbers {
        match (
            expected_by_page.get(&page_num),
            observed_by_page.get(&page_num),
        ) {
            (Some(exp), Some(obs)) => {
                pages.push(grade_page_pair(page_num, exp, obs, thresholds)?);
            }
            (Some(_), None) => {
                pages.push(PageGradedOutcome {
                    page: page_num,
                    geometry_passed: false,
                    render_covers_page: false,
                    render: None,
                    passed: false,
                    detail: vec![format!("page:{page_num}:missing")],
                });
            }
            (None, Some(obs)) => {
                pages.push(PageGradedOutcome {
                    page: page_num,
                    geometry_passed: false,
                    render_covers_page: render_covers_page(&obs.render, &obs.geometry),
                    render: None,
                    passed: false,
                    detail: vec![format!("page:{page_num}:unexpected")],
                });
            }
            (None, None) => {}
        }
    }

    aggregate_graded_assessment(
        &expected.canonical_text,
        &observed.canonical_text,
        pages,
        thresholds,
    )
}
