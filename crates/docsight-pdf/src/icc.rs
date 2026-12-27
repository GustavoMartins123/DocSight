use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

const D50_TO_D65_M: [[f64; 3]; 3] = [
    [0.955_576_6, -0.023_039_3, 0.063_163_6],
    [-0.028_289_5, 1.009_941_6, 0.021_007_7],
    [0.012_298_2, -0.020_483_0, 1.329_909_8],
];

const XYZ_D65_TO_LINEAR_SRGB: [[f64; 3]; 3] = [
    [3.240_454_2, -1.537_138_5, -0.498_531_4],
    [-0.969_266_0, 1.876_010_8, 0.041_556_0],
    [0.055_643_4, -0.204_025_9, 1.057_225_2],
];

#[derive(Clone, Debug)]
enum TrcCurve {
    Identity,
    Gamma(f64),
    Lut(Vec<f32>),
    Parametric { func_type: u16, params: [f64; 7] },
}

impl TrcCurve {
    fn eval(&self, input: f64) -> f64 {
        let x = if input.is_finite() {
            input.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let y = match self {
            Self::Identity => x,
            Self::Gamma(gamma) => x.powf(*gamma),
            Self::Lut(table) => {
                if table.is_empty() {
                    return 0.0;
                }
                if table.len() == 1 {
                    return f64::from(table[0]).clamp(0.0, 1.0);
                }
                let scaled = x * ((table.len() - 1) as f64);
                let low = scaled.floor() as usize;
                let high = low.saturating_add(1).min(table.len() - 1);
                let frac = scaled - (low as f64);
                let a = f64::from(table[low]);
                let b = f64::from(table[high]);
                a + (b - a) * frac
            }
            Self::Parametric { func_type, params } => {
                let g = params[0];
                let a = params[1];
                let b = params[2];
                let c = params[3];
                let d = params[4];
                let e = params[5];
                let f = params[6];
                match func_type {
                    0 => x.powf(g),
                    1 => {
                        if x >= -b / a {
                            (a * x + b).max(0.0).powf(g)
                        } else {
                            0.0
                        }
                    }
                    2 => {
                        if x >= -b / a {
                            (a * x + b).max(0.0).powf(g) + c
                        } else {
                            c
                        }
                    }
                    3 => {
                        if x >= d {
                            (a * x + b).max(0.0).powf(g)
                        } else {
                            c * x
                        }
                    }
                    4 => {
                        if x >= d {
                            (a * x + b).max(0.0).powf(g) + e
                        } else {
                            c * x + f
                        }
                    }
                    _ => 0.0,
                }
            }
        };
        if y.is_finite() {
            y.clamp(0.0, 1.0)
        } else {
            0.0
        }
    }
}

#[derive(Clone, Debug)]
enum IccModel {
    Rgb {
        rgb_to_srgb: [[f64; 3]; 3],
        r_trc: TrcCurve,
        g_trc: TrcCurve,
        b_trc: TrcCurve,
    },
    Gray {
        k_trc: TrcCurve,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct IccProfile {
    model: IccModel,
    digest: [u8; 32],
}

impl IccProfile {
    pub(crate) fn parse(bytes: &[u8], expected_components: usize) -> Option<Self> {
        if bytes.len() < 132 {
            return None;
        }
        let declared_size = read_u32_be(bytes, 0)? as usize;
        if declared_size < 132 || declared_size > bytes.len() {
            return None;
        }
        let data = &bytes[..declared_size];
        let major_version = data[8];
        if !matches!(major_version, 2 | 4) {
            return None;
        }
        let device_class = &data[12..16];
        if !matches!(device_class, b"mntr" | b"scnr" | b"prtr" | b"spac") {
            return None;
        }
        let color_space = &data[16..20];
        let pcs = &data[20..24];
        if pcs != b"XYZ " {
            return None;
        }
        if &data[36..40] != b"acsp" {
            return None;
        }
        let tag_count = read_u32_be(data, 128)? as usize;
        let table_bytes = tag_count.checked_mul(12)?;
        let table_end = 132_usize.checked_add(table_bytes)?;
        if table_end > data.len() {
            return None;
        }
        let mut tags: BTreeMap<[u8; 4], &[u8]> = BTreeMap::new();
        for index in 0..tag_count {
            let entry_offset = 132_usize.checked_add(index.checked_mul(12)?)?;
            let sig: [u8; 4] = data[entry_offset..entry_offset + 4].try_into().ok()?;
            let offset = read_u32_be(data, entry_offset + 4)? as usize;
            let size = read_u32_be(data, entry_offset + 8)? as usize;
            let end = offset.checked_add(size)?;
            if end > data.len() {
                return None;
            }
            if tags.insert(sig, &data[offset..end]).is_some() {
                return None;
            }
        }
        let model = match (expected_components, color_space) {
            (3, b"RGB ") => {
                let r_xyz = parse_xyz_tag(tags.get(b"rXYZ")?)?;
                let g_xyz = parse_xyz_tag(tags.get(b"gXYZ")?)?;
                let b_xyz = parse_xyz_tag(tags.get(b"bXYZ")?)?;
                let r_trc = parse_trc_tag(tags.get(b"rTRC")?)?;
                let g_trc = parse_trc_tag(tags.get(b"gTRC")?)?;
                let b_trc = parse_trc_tag(tags.get(b"bTRC")?)?;
                let rgb_to_d50 = [
                    [r_xyz[0], g_xyz[0], b_xyz[0]],
                    [r_xyz[1], g_xyz[1], b_xyz[1]],
                    [r_xyz[2], g_xyz[2], b_xyz[2]],
                ];
                let d50_to_srgb = mul_3x3(XYZ_D65_TO_LINEAR_SRGB, D50_TO_D65_M);
                let rgb_to_srgb = mul_3x3(d50_to_srgb, rgb_to_d50);
                if rgb_to_srgb
                    .iter()
                    .flat_map(|row| row.iter())
                    .any(|value| !value.is_finite())
                {
                    return None;
                }
                IccModel::Rgb {
                    rgb_to_srgb,
                    r_trc,
                    g_trc,
                    b_trc,
                }
            }
            (1, b"GRAY") => {
                let k_trc = parse_trc_tag(tags.get(b"kTRC")?)?;
                IccModel::Gray { k_trc }
            }
            _ => return None,
        };
        let digest: [u8; 32] = Sha256::digest(data).into();
        Some(Self { model, digest })
    }

    pub(crate) fn components(&self) -> usize {
        match self.model {
            IccModel::Rgb { .. } => 3,
            IccModel::Gray { .. } => 1,
        }
    }

    pub(crate) fn digest(&self) -> &[u8; 32] {
        &self.digest
    }

    pub(crate) fn eval_to_srgb(&self, values: &[f32]) -> Option<[u8; 3]> {
        match &self.model {
            IccModel::Rgb {
                rgb_to_srgb,
                r_trc,
                g_trc,
                b_trc,
            } => {
                if values.len() != 3 || values.iter().any(|value| !value.is_finite()) {
                    return None;
                }
                let lin = [
                    r_trc.eval(f64::from(values[0])),
                    g_trc.eval(f64::from(values[1])),
                    b_trc.eval(f64::from(values[2])),
                ];
                let r = rgb_to_srgb[0][0] * lin[0]
                    + rgb_to_srgb[0][1] * lin[1]
                    + rgb_to_srgb[0][2] * lin[2];
                let g = rgb_to_srgb[1][0] * lin[0]
                    + rgb_to_srgb[1][1] * lin[1]
                    + rgb_to_srgb[1][2] * lin[2];
                let b = rgb_to_srgb[2][0] * lin[0]
                    + rgb_to_srgb[2][1] * lin[1]
                    + rgb_to_srgb[2][2] * lin[2];
                Some([linear_to_srgb(r), linear_to_srgb(g), linear_to_srgb(b)])
            }
            IccModel::Gray { k_trc } => {
                if values.len() != 1 || !values[0].is_finite() {
                    return None;
                }
                let v = linear_to_srgb(k_trc.eval(f64::from(values[0])));
                Some([v, v, v])
            }
        }
    }
}

fn read_u32_be(data: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    let slice: [u8; 4] = data.get(offset..end)?.try_into().ok()?;
    Some(u32::from_be_bytes(slice))
}

fn read_u16_be(data: &[u8], offset: usize) -> Option<u16> {
    let end = offset.checked_add(2)?;
    let slice: [u8; 2] = data.get(offset..end)?.try_into().ok()?;
    Some(u16::from_be_bytes(slice))
}

fn read_s15_fixed_16(data: &[u8], offset: usize) -> Option<f64> {
    let end = offset.checked_add(4)?;
    let slice: [u8; 4] = data.get(offset..end)?.try_into().ok()?;
    let value = f64::from(i32::from_be_bytes(slice)) / 65_536.0;
    value.is_finite().then_some(value)
}

fn parse_xyz_tag(tag: &[u8]) -> Option<[f64; 3]> {
    if tag.len() < 20 || &tag[0..4] != b"XYZ " {
        return None;
    }
    Some([
        read_s15_fixed_16(tag, 8)?,
        read_s15_fixed_16(tag, 12)?,
        read_s15_fixed_16(tag, 16)?,
    ])
}

fn parse_trc_tag(tag: &[u8]) -> Option<TrcCurve> {
    if tag.len() < 12 {
        return None;
    }
    match &tag[0..4] {
        b"curv" => {
            let count = read_u32_be(tag, 8)? as usize;
            match count {
                0 => Some(TrcCurve::Identity),
                1 => {
                    let raw = read_u16_be(tag, 12)?;
                    let gamma = f64::from(raw) / 256.0;
                    if !gamma.is_finite() || gamma <= 0.0 {
                        return None;
                    }
                    Some(TrcCurve::Gamma(gamma))
                }
                _ => {
                    let data_bytes = count.checked_mul(2)?;
                    let end = 12_usize.checked_add(data_bytes)?;
                    if end > tag.len() {
                        return None;
                    }
                    let mut table = Vec::with_capacity(count);
                    for index in 0..count {
                        let raw = read_u16_be(tag, 12 + index * 2)?;
                        table.push(f32::from(raw) / 65_535.0);
                    }
                    Some(TrcCurve::Lut(table))
                }
            }
        }
        b"para" => {
            let func_type = read_u16_be(tag, 8)?;
            let param_count = match func_type {
                0 => 1,
                1 => 3,
                2 => 4,
                3 => 5,
                4 => 7,
                _ => return None,
            };
            let end = 12_usize.checked_add(param_count * 4)?;
            if end > tag.len() {
                return None;
            }
            let mut params = [0.0_f64; 7];
            for (index, slot) in params.iter_mut().take(param_count).enumerate() {
                *slot = read_s15_fixed_16(tag, 12 + index * 4)?;
            }
            if params[0] <= 0.0 {
                return None;
            }
            if matches!(func_type, 1 | 2) && params[1] == 0.0 {
                return None;
            }
            Some(TrcCurve::Parametric { func_type, params })
        }
        _ => None,
    }
}

fn mul_3x3(a: [[f64; 3]; 3], b: [[f64; 3]; 3]) -> [[f64; 3]; 3] {
    let mut out = [[0.0_f64; 3]; 3];
    for i in 0..3 {
        for j in 0..3 {
            out[i][j] = a[i][0] * b[0][j] + a[i][1] * b[1][j] + a[i][2] * b[2][j];
        }
    }
    out
}

fn linear_to_srgb(value: f64) -> u8 {
    let c = if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let encoded = if c <= 0.003_130_8 {
        12.92 * c
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    (encoded.clamp(0.0, 1.0) * 255.0).round() as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_s15_fixed_16(value: f64) -> [u8; 4] {
        ((value * 65_536.0).round() as i32).to_be_bytes()
    }

    fn build_profile(color_space: &[u8; 4], pcs: &[u8; 4], tags: &[([u8; 4], Vec<u8>)]) -> Vec<u8> {
        let mut data = vec![0_u8; 132 + tags.len() * 12];
        data[8] = 2;
        data[12..16].copy_from_slice(b"mntr");
        data[16..20].copy_from_slice(color_space);
        data[20..24].copy_from_slice(pcs);
        data[36..40].copy_from_slice(b"acsp");
        data[128..132].copy_from_slice(&(tags.len() as u32).to_be_bytes());
        for (index, (sig, body)) in tags.iter().enumerate() {
            let offset = data.len() as u32;
            let size = body.len() as u32;
            let entry = 132 + index * 12;
            data[entry..entry + 4].copy_from_slice(sig);
            data[entry + 4..entry + 8].copy_from_slice(&offset.to_be_bytes());
            data[entry + 8..entry + 12].copy_from_slice(&size.to_be_bytes());
            data.extend_from_slice(body);
        }
        let total = data.len() as u32;
        data[0..4].copy_from_slice(&total.to_be_bytes());
        data
    }

    fn xyz_tag(x: f64, y: f64, z: f64) -> Vec<u8> {
        let mut tag = Vec::with_capacity(20);
        tag.extend_from_slice(b"XYZ ");
        tag.extend_from_slice(&[0; 4]);
        tag.extend_from_slice(&to_s15_fixed_16(x));
        tag.extend_from_slice(&to_s15_fixed_16(y));
        tag.extend_from_slice(&to_s15_fixed_16(z));
        tag
    }

    fn curv_gamma(gamma: f64) -> Vec<u8> {
        let mut tag = Vec::with_capacity(14);
        tag.extend_from_slice(b"curv");
        tag.extend_from_slice(&[0; 4]);
        tag.extend_from_slice(&1_u32.to_be_bytes());
        tag.extend_from_slice(&((gamma * 256.0).round() as u16).to_be_bytes());
        tag
    }

    fn curv_identity() -> Vec<u8> {
        let mut tag = Vec::with_capacity(12);
        tag.extend_from_slice(b"curv");
        tag.extend_from_slice(&[0; 4]);
        tag.extend_from_slice(&0_u32.to_be_bytes());
        tag
    }

    fn curv_lut(samples: &[u16]) -> Vec<u8> {
        let mut tag = Vec::with_capacity(12 + samples.len() * 2);
        tag.extend_from_slice(b"curv");
        tag.extend_from_slice(&[0; 4]);
        tag.extend_from_slice(&(samples.len() as u32).to_be_bytes());
        for sample in samples {
            tag.extend_from_slice(&sample.to_be_bytes());
        }
        tag
    }

    fn para_tag(func_type: u16, params: &[f64]) -> Vec<u8> {
        let mut tag = Vec::with_capacity(12 + params.len() * 4);
        tag.extend_from_slice(b"para");
        tag.extend_from_slice(&[0; 4]);
        tag.extend_from_slice(&func_type.to_be_bytes());
        tag.extend_from_slice(&[0, 0]);
        for param in params {
            tag.extend_from_slice(&to_s15_fixed_16(*param));
        }
        tag
    }

    fn srgb_matrix_tags(trc: Vec<u8>) -> Vec<([u8; 4], Vec<u8>)> {
        vec![
            (*b"rXYZ", xyz_tag(0.436_074_7, 0.222_504_5, 0.013_932_2)),
            (*b"gXYZ", xyz_tag(0.385_064_9, 0.716_878_6, 0.097_104_5)),
            (*b"bXYZ", xyz_tag(0.143_080_4, 0.060_616_9, 0.714_173_3)),
            (*b"rTRC", trc.clone()),
            (*b"gTRC", trc.clone()),
            (*b"bTRC", trc),
        ]
    }

    #[test]
    fn parses_and_evaluates_rgb_matrix_trc_variants() -> Result<(), &'static str> {
        let lut = curv_lut(&[0, 16_384, 32_768, 49_152, 65_535]);
        let cases = [
            (curv_identity(), [0.5, 0.0, 1.0], [188, 0, 255]),
            (curv_gamma(2.2), [0.5, 0.5, 0.5], [128, 128, 128]),
            (lut, [0.5, 0.0, 1.0], [188, 0, 255]),
            (para_tag(0, &[2.2]), [0.5, 0.5, 0.5], [128, 128, 128]),
            (
                para_tag(1, &[2.4, 1.0 / 1.055, 0.055 / 1.055]),
                [0.5, 0.0, 1.0],
                [128, 3, 255],
            ),
            (
                para_tag(2, &[2.4, 1.0 / 1.055, 0.055 / 1.055, 0.0]),
                [0.5, 0.0, 1.0],
                [128, 3, 255],
            ),
            (
                para_tag(3, &[2.4, 1.0 / 1.055, 0.055 / 1.055, 1.0 / 12.92, 0.040_45]),
                [0.5, 0.25, 0.75],
                [128, 64, 191],
            ),
            (
                para_tag(
                    4,
                    &[
                        2.4,
                        1.0 / 1.055,
                        0.055 / 1.055,
                        1.0 / 12.92,
                        0.040_45,
                        0.0,
                        0.0,
                    ],
                ),
                [0.5, 0.25, 0.75],
                [128, 64, 191],
            ),
        ];
        for (trc, input, expected) in cases {
            let bytes = build_profile(b"RGB ", b"XYZ ", &srgb_matrix_tags(trc));
            let profile = IccProfile::parse(&bytes, 3)
                .ok_or("valid RGB Matrix-TRC profile failed to parse")?;
            let rgb = profile
                .eval_to_srgb(&input)
                .ok_or("valid RGB evaluation failed")?;
            for ch in 0..3 {
                assert!(
                    rgb[ch].abs_diff(expected[ch]) <= 2,
                    "actual={rgb:?} expected={expected:?} input={input:?}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn parses_and_evaluates_gray_profile() -> Result<(), &'static str> {
        let bytes = build_profile(b"GRAY", b"XYZ ", &[(*b"kTRC", curv_gamma(2.2))]);
        let profile = IccProfile::parse(&bytes, 1).ok_or("valid GRAY profile failed to parse")?;
        assert_eq!(profile.components(), 1);
        assert_eq!(profile.eval_to_srgb(&[0.0]), Some([0, 0, 0]));
        assert_eq!(profile.eval_to_srgb(&[1.0]), Some([255, 255, 255]));
        let mid = profile.eval_to_srgb(&[0.5]).ok_or("gray eval failed")?;
        assert!(mid[0].abs_diff(128) <= 2 && mid[0] == mid[1] && mid[1] == mid[2]);
        Ok(())
    }

    #[test]
    fn rejects_invalid_truncated_cmyk_and_lab_pcs_profiles() {
        assert!(IccProfile::parse(b"icc!", 3).is_none());
        let valid_rgb = build_profile(b"RGB ", b"XYZ ", &srgb_matrix_tags(curv_gamma(2.2)));
        assert!(IccProfile::parse(&valid_rgb[..valid_rgb.len() - 1], 3).is_none());
        assert!(IccProfile::parse(&valid_rgb, 1).is_none());
        let lab_pcs = build_profile(b"RGB ", b"Lab ", &srgb_matrix_tags(curv_gamma(2.2)));
        assert!(IccProfile::parse(&lab_pcs, 3).is_none());
        let cmyk = build_profile(b"CMYK", b"XYZ ", &[]);
        assert!(IccProfile::parse(&cmyk, 4).is_none());
        let bad_para = build_profile(b"GRAY", b"XYZ ", &[(*b"kTRC", para_tag(5, &[2.2]))]);
        assert!(IccProfile::parse(&bad_para, 1).is_none());
        let zero_a_para = build_profile(
            b"GRAY",
            b"XYZ ",
            &[(*b"kTRC", para_tag(1, &[2.2, 0.0, 0.0]))],
        );
        assert!(IccProfile::parse(&zero_a_para, 1).is_none());
        let mut bad_sig = valid_rgb.clone();
        bad_sig[36..40].copy_from_slice(b"nope");
        assert!(IccProfile::parse(&bad_sig, 3).is_none());
    }
}
