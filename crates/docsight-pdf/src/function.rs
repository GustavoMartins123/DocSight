use crate::syntax::{StreamValue, Value, malformed};
use docsight_core::DocsightError;
use std::collections::BTreeMap;

const MAX_FUNCTION_DEPTH: usize = 16;
const MAX_SAMPLED_DIMENSIONS: usize = 8;
const MAX_PS_DEPTH: usize = 32;
const MAX_PS_STACK: usize = 256;
const MAX_PS_OPS: usize = 10_000;

#[derive(Clone, Debug)]
pub(crate) enum PdfFunction {
    Sampled(SampledFunction),
    Exponential(ExponentialFunction),
    Stitching(StitchingFunction),
    PostScript(PostScriptFunction),
}

#[derive(Clone, Debug)]
pub(crate) struct SampledFunction {
    domain: Vec<(f32, f32)>,
    range: Vec<(f32, f32)>,
    size: Vec<usize>,
    bits_per_sample: u8,
    encode: Vec<(f32, f32)>,
    decode: Vec<(f32, f32)>,
    samples: Vec<u8>,
}

#[derive(Clone, Debug)]
pub(crate) struct ExponentialFunction {
    domain: (f32, f32),
    range: Option<Vec<(f32, f32)>>,
    c0: Vec<f32>,
    c1: Vec<f32>,
    n: f64,
}

#[derive(Clone, Debug)]
pub(crate) struct StitchingFunction {
    domain: (f32, f32),
    range: Option<Vec<(f32, f32)>>,
    functions: Vec<PdfFunction>,
    bounds: Vec<f32>,
    encode: Vec<(f32, f32)>,
}

#[derive(Clone, Debug)]
pub(crate) struct PostScriptFunction {
    domain: Vec<(f32, f32)>,
    range: Vec<(f32, f32)>,
    body: Vec<PsToken>,
}

#[derive(Clone, Debug)]
enum PsToken {
    Int(i32),
    Real(f64),
    Bool(bool),
    Op(PsOp),
    Procedure(Vec<PsToken>),
}

#[derive(Clone, Copy, Debug)]
enum PsOp {
    Abs,
    Add,
    And,
    Atan,
    Bitshift,
    Ceiling,
    Copy,
    Cos,
    Cvi,
    Cvr,
    Div,
    Dup,
    Eq,
    Exch,
    Exp,
    Floor,
    Ge,
    Gt,
    Idiv,
    If,
    IfElse,
    Index,
    Le,
    Ln,
    Log,
    Lt,
    Mod,
    Mul,
    Ne,
    Neg,
    Not,
    Or,
    Pop,
    Roll,
    Round,
    Sin,
    Sqrt,
    Sub,
    Truncate,
    Xor,
}

#[derive(Clone, Copy, Debug)]
enum PsVal {
    Int(i32),
    Real(f64),
    Bool(bool),
}

impl PsVal {
    fn as_f64(self) -> Result<f64, DocsightError> {
        match self {
            Self::Int(value) => Ok(f64::from(value)),
            Self::Real(value) if value.is_finite() => Ok(value),
            Self::Real(_) => Err(malformed(
                "PDF function calculator produced non-finite value",
            )),
            Self::Bool(_) => Err(malformed(
                "PDF function calculator expected numeric operand",
            )),
        }
    }

    fn as_i32(self) -> Result<i32, DocsightError> {
        match self {
            Self::Int(value) => Ok(value),
            Self::Real(_) | Self::Bool(_) => Err(malformed(
                "PDF function calculator expected integer operand",
            )),
        }
    }

    fn as_bool(self) -> Result<bool, DocsightError> {
        match self {
            Self::Bool(value) => Ok(value),
            Self::Int(_) | Self::Real(_) => Err(malformed(
                "PDF function calculator expected boolean operand",
            )),
        }
    }
}

impl PdfFunction {
    pub(crate) fn parse(
        value: &Value,
        resolve: &impl Fn(&Value) -> Result<Value, DocsightError>,
        decode_stream: &impl Fn(&StreamValue) -> Result<Vec<u8>, DocsightError>,
    ) -> Result<Self, DocsightError> {
        Self::parse_depth(value, resolve, decode_stream, 0)
    }

    fn parse_depth(
        value: &Value,
        resolve: &impl Fn(&Value) -> Result<Value, DocsightError>,
        decode_stream: &impl Fn(&StreamValue) -> Result<Vec<u8>, DocsightError>,
        depth: usize,
    ) -> Result<Self, DocsightError> {
        if depth > MAX_FUNCTION_DEPTH {
            return Err(DocsightError::ResourceLimit {
                resource: "PDF function nesting depth".to_owned(),
                limit: MAX_FUNCTION_DEPTH as u64,
            });
        }
        let resolved = resolve(value)?;
        let (dict, stream) = match &resolved {
            Value::Dict(dict) => (dict, None),
            Value::Stream(stream) => (&stream.dict, Some(stream)),
            _ => return Err(malformed("PDF function must be a dictionary or stream")),
        };
        let function_type = match dict.get("FunctionType") {
            Some(value) => match resolve(value)? {
                Value::Int(kind) => kind,
                _ => return Err(malformed("PDF FunctionType must be an integer")),
            },
            None => return Err(malformed("PDF function is missing FunctionType")),
        };
        match function_type {
            0 => {
                let stream =
                    stream.ok_or_else(|| malformed("PDF FunctionType 0 must be a stream"))?;
                Self::parse_sampled(dict, stream, resolve, decode_stream).map(Self::Sampled)
            }
            2 => Self::parse_exponential(dict, resolve).map(Self::Exponential),
            3 => Self::parse_stitching(dict, resolve, decode_stream, depth).map(Self::Stitching),
            4 => {
                let stream =
                    stream.ok_or_else(|| malformed("PDF FunctionType 4 must be a stream"))?;
                Self::parse_postscript(dict, stream, resolve, decode_stream).map(Self::PostScript)
            }
            other => Err(DocsightError::UnsupportedFeature {
                feature: format!("PDF FunctionType {other}"),
            }),
        }
    }

    pub(crate) fn input_count(&self) -> usize {
        match self {
            Self::Sampled(func) => func.domain.len(),
            Self::Exponential(_) | Self::Stitching(_) => 1,
            Self::PostScript(func) => func.domain.len(),
        }
    }

    pub(crate) fn output_count(&self) -> usize {
        match self {
            Self::Sampled(func) => func.range.len(),
            Self::Exponential(func) => func.c0.len(),
            Self::Stitching(func) => func
                .range
                .as_ref()
                .map_or_else(|| func.functions[0].output_count(), Vec::len),
            Self::PostScript(func) => func.range.len(),
        }
    }

    pub(crate) fn eval(&self, inputs: &[f32], out: &mut Vec<f32>) -> Result<(), DocsightError> {
        out.clear();
        match self {
            Self::Sampled(func) => func.eval(inputs, out),
            Self::Exponential(func) => func.eval(inputs, out),
            Self::Stitching(func) => func.eval(inputs, out),
            Self::PostScript(func) => func.eval(inputs, out),
        }
    }

    fn parse_sampled(
        dict: &BTreeMap<String, Value>,
        stream: &StreamValue,
        resolve: &impl Fn(&Value) -> Result<Value, DocsightError>,
        decode_stream: &impl Fn(&StreamValue) -> Result<Vec<u8>, DocsightError>,
    ) -> Result<SampledFunction, DocsightError> {
        let domain = required_pairs(dict, "Domain", resolve)?;
        if domain.len() > MAX_SAMPLED_DIMENSIONS {
            return Err(DocsightError::ResourceLimit {
                resource: "PDF FunctionType 0 input dimensions".to_owned(),
                limit: MAX_SAMPLED_DIMENSIONS as u64,
            });
        }
        let range = required_pairs(dict, "Range", resolve)?;
        let size_values = required_array(dict, "Size", resolve)?;
        if size_values.len() != domain.len() {
            return Err(malformed(
                "PDF FunctionType 0 Size length must match Domain dimensions",
            ));
        }
        let mut size = Vec::with_capacity(size_values.len());
        let mut total_points = 1_usize;
        for value in size_values {
            let dim = match resolve(&value)? {
                Value::Int(dim) if dim >= 1 => usize::try_from(dim)
                    .map_err(|_| malformed("PDF FunctionType 0 Size overflows"))?,
                _ => {
                    return Err(malformed(
                        "PDF FunctionType 0 Size entries must be positive integers",
                    ));
                }
            };
            total_points = total_points
                .checked_mul(dim)
                .ok_or_else(|| malformed("PDF FunctionType 0 sample table overflows"))?;
            size.push(dim);
        }
        let bits_per_sample = match dict.get("BitsPerSample") {
            Some(value) => match resolve(value)? {
                Value::Int(bits @ (1 | 2 | 4 | 8 | 12 | 16 | 24 | 32)) => bits as u8,
                _ => {
                    return Err(malformed(
                        "PDF FunctionType 0 BitsPerSample must be 1, 2, 4, 8, 12, 16, 24, or 32",
                    ));
                }
            },
            None => return Err(malformed("PDF FunctionType 0 is missing BitsPerSample")),
        };
        if let Some(value) = dict.get("Order") {
            match resolve(value)? {
                Value::Int(1) => {}
                Value::Int(3) => {
                    return Err(DocsightError::UnsupportedFeature {
                        feature: "PDF FunctionType 0 cubic spline Order 3".to_owned(),
                    });
                }
                _ => return Err(malformed("PDF FunctionType 0 Order must be 1 or 3")),
            }
        }
        let encode = match dict.get("Encode") {
            Some(_) => {
                let pairs = required_unrestricted_pairs(dict, "Encode", resolve)?;
                if pairs.len() != domain.len() {
                    return Err(malformed(
                        "PDF FunctionType 0 Encode length must match Domain dimensions",
                    ));
                }
                pairs
            }
            None => size
                .iter()
                .map(|&dim| (0.0, dim.saturating_sub(1) as f32))
                .collect(),
        };
        let decode = match dict.get("Decode") {
            Some(_) => {
                let pairs = required_unrestricted_pairs(dict, "Decode", resolve)?;
                if pairs.len() != range.len() {
                    return Err(malformed(
                        "PDF FunctionType 0 Decode length must match Range dimensions",
                    ));
                }
                pairs
            }
            None => range.clone(),
        };
        let total_samples = total_points
            .checked_mul(range.len())
            .ok_or_else(|| malformed("PDF FunctionType 0 sample count overflows"))?;
        let total_bits = total_samples
            .checked_mul(usize::from(bits_per_sample))
            .ok_or_else(|| malformed("PDF FunctionType 0 bit length overflows"))?;
        let expected_bytes = total_bits.div_ceil(8);
        let samples = decode_stream(stream)?;
        if samples.len() < expected_bytes {
            return Err(malformed(
                "PDF FunctionType 0 sample stream is shorter than declared Size",
            ));
        }
        Ok(SampledFunction {
            domain,
            range,
            size,
            bits_per_sample,
            encode,
            decode,
            samples,
        })
    }

    fn parse_exponential(
        dict: &BTreeMap<String, Value>,
        resolve: &impl Fn(&Value) -> Result<Value, DocsightError>,
    ) -> Result<ExponentialFunction, DocsightError> {
        let domain_pairs = required_pairs(dict, "Domain", resolve)?;
        if domain_pairs.len() != 1 {
            return Err(malformed(
                "PDF FunctionType 2 Domain must contain exactly two numbers",
            ));
        }
        let n = match dict.get("N") {
            Some(value) => f64::from(pdf_real(&resolve(value)?, "FunctionType 2 N")?),
            None => return Err(malformed("PDF FunctionType 2 is missing N")),
        };
        if !n.is_finite() {
            return Err(malformed("PDF FunctionType 2 N must be finite"));
        }
        let c0 = match dict.get("C0") {
            Some(_) => required_numbers(dict, "C0", resolve)?,
            None => vec![0.0],
        };
        let c1 = match dict.get("C1") {
            Some(_) => required_numbers(dict, "C1", resolve)?,
            None => vec![1.0],
        };
        if c0.is_empty() || c0.len() != c1.len() {
            return Err(malformed(
                "PDF FunctionType 2 C0 and C1 must be non-empty and have the same length",
            ));
        }
        let range = match dict.get("Range") {
            Some(_) => {
                let pairs = required_pairs(dict, "Range", resolve)?;
                if pairs.len() != c0.len() {
                    return Err(malformed(
                        "PDF FunctionType 2 Range length must match C0 and C1",
                    ));
                }
                Some(pairs)
            }
            None => None,
        };
        Ok(ExponentialFunction {
            domain: domain_pairs[0],
            range,
            c0,
            c1,
            n,
        })
    }

    fn parse_stitching(
        dict: &BTreeMap<String, Value>,
        resolve: &impl Fn(&Value) -> Result<Value, DocsightError>,
        decode_stream: &impl Fn(&StreamValue) -> Result<Vec<u8>, DocsightError>,
        depth: usize,
    ) -> Result<StitchingFunction, DocsightError> {
        let domain_pairs = required_pairs(dict, "Domain", resolve)?;
        if domain_pairs.len() != 1 {
            return Err(malformed(
                "PDF FunctionType 3 Domain must contain exactly two numbers",
            ));
        }
        let domain = domain_pairs[0];
        let function_values = required_array(dict, "Functions", resolve)?;
        if function_values.is_empty() {
            return Err(malformed("PDF FunctionType 3 Functions must be non-empty"));
        }
        let mut functions = Vec::with_capacity(function_values.len());
        let mut expected_outputs = None;
        for value in &function_values {
            let func = Self::parse_depth(value, resolve, decode_stream, depth + 1)?;
            if func.input_count() != 1 {
                return Err(malformed(
                    "PDF FunctionType 3 sub-functions must take one input",
                ));
            }
            match expected_outputs {
                None => expected_outputs = Some(func.output_count()),
                Some(count) if count == func.output_count() => {}
                Some(_) => {
                    return Err(malformed(
                        "PDF FunctionType 3 sub-functions must produce equal output counts",
                    ));
                }
            }
            functions.push(func);
        }
        let output_count = expected_outputs.unwrap_or(0);
        let bounds = required_numbers(dict, "Bounds", resolve)?;
        if bounds.len() + 1 != functions.len() {
            return Err(malformed(
                "PDF FunctionType 3 Bounds length must equal Functions length minus one",
            ));
        }
        let mut prev = domain.0;
        for &bound in &bounds {
            if bound < prev || bound > domain.1 {
                return Err(malformed(
                    "PDF FunctionType 3 Bounds must be non-decreasing within Domain",
                ));
            }
            prev = bound;
        }
        let encode = required_unrestricted_pairs(dict, "Encode", resolve)?;
        if encode.len() != functions.len() {
            return Err(malformed(
                "PDF FunctionType 3 Encode length must match Functions",
            ));
        }
        let range = match dict.get("Range") {
            Some(_) => {
                let pairs = required_pairs(dict, "Range", resolve)?;
                if pairs.len() != output_count {
                    return Err(malformed(
                        "PDF FunctionType 3 Range length must match sub-function outputs",
                    ));
                }
                Some(pairs)
            }
            None => None,
        };
        Ok(StitchingFunction {
            domain,
            range,
            functions,
            bounds,
            encode,
        })
    }

    fn parse_postscript(
        dict: &BTreeMap<String, Value>,
        stream: &StreamValue,
        resolve: &impl Fn(&Value) -> Result<Value, DocsightError>,
        decode_stream: &impl Fn(&StreamValue) -> Result<Vec<u8>, DocsightError>,
    ) -> Result<PostScriptFunction, DocsightError> {
        let domain = required_pairs(dict, "Domain", resolve)?;
        if domain.len() > MAX_SAMPLED_DIMENSIONS {
            return Err(DocsightError::ResourceLimit {
                resource: "PDF FunctionType 4 input dimensions".to_owned(),
                limit: MAX_SAMPLED_DIMENSIONS as u64,
            });
        }
        let range = required_pairs(dict, "Range", resolve)?;
        let bytes = decode_stream(stream)?;
        let body = parse_ps_program(&bytes)?;
        Ok(PostScriptFunction {
            domain,
            range,
            body,
        })
    }
}

impl SampledFunction {
    fn eval(&self, inputs: &[f32], out: &mut Vec<f32>) -> Result<(), DocsightError> {
        let m = self.domain.len();
        let n = self.range.len();
        if inputs.len() != m {
            return Err(malformed(
                "PDF FunctionType 0 input count does not match Domain",
            ));
        }
        let mut coords = Vec::with_capacity(m);
        for (index, &raw) in inputs.iter().enumerate() {
            if !raw.is_finite() {
                return Err(malformed("PDF FunctionType 0 received non-finite input"));
            }
            let (dmin, dmax) = self.domain[index];
            let (emin, emax) = self.encode[index];
            let clamped = raw.clamp(dmin, dmax);
            let encoded = interpolate(clamped, dmin, dmax, emin, emax)?;
            let max_idx = self.size[index].saturating_sub(1) as f32;
            coords.push(encoded.clamp(0.0, max_idx));
        }
        let max_sample = if self.bits_per_sample == 32 {
            u32::MAX as f64
        } else {
            ((1_u64 << self.bits_per_sample) - 1) as f64
        };
        let mut strides = vec![1_usize; m];
        for index in 1..m {
            strides[index] = strides[index - 1]
                .checked_mul(self.size[index - 1])
                .ok_or_else(|| malformed("PDF FunctionType 0 stride overflows"))?;
        }
        let mut lows = Vec::with_capacity(m);
        let mut highs = Vec::with_capacity(m);
        let mut fracs = Vec::with_capacity(m);
        for (index, &coord) in coords.iter().enumerate() {
            let low = coord.floor() as usize;
            let high = (low + 1).min(self.size[index].saturating_sub(1));
            lows.push(low);
            highs.push(high);
            fracs.push(f64::from(coord - low as f32));
        }
        out.resize(n, 0.0);
        for (out_idx, slot) in out.iter_mut().enumerate() {
            let interpolated =
                self.interp_dimension(m, out_idx, &lows, &highs, &fracs, &strides, 0);
            let (dec_min, dec_max) = self.decode[out_idx];
            let decoded = f64::from(dec_min)
                + (interpolated / max_sample) * (f64::from(dec_max) - f64::from(dec_min));
            if !decoded.is_finite() {
                return Err(malformed("PDF FunctionType 0 produced a non-finite output"));
            }
            let narrowed = decoded as f32;
            if !narrowed.is_finite() {
                return Err(malformed("PDF FunctionType 0 output overflowed f32"));
            }
            let (rmin, rmax) = self.range[out_idx];
            *slot = narrowed.clamp(rmin, rmax);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn interp_dimension(
        &self,
        dim: usize,
        out_idx: usize,
        lows: &[usize],
        highs: &[usize],
        fracs: &[f64],
        strides: &[usize],
        linear_offset: usize,
    ) -> f64 {
        if dim == 0 {
            let sample_index = linear_offset * self.range.len() + out_idx;
            return read_sample(&self.samples, sample_index, self.bits_per_sample) as f64;
        }
        let axis = dim - 1;
        let low = lows[axis];
        let high = highs[axis];
        let stride = strides[axis];
        let v0 = self.interp_dimension(
            axis,
            out_idx,
            lows,
            highs,
            fracs,
            strides,
            linear_offset + low * stride,
        );
        if low == high {
            return v0;
        }
        let v1 = self.interp_dimension(
            axis,
            out_idx,
            lows,
            highs,
            fracs,
            strides,
            linear_offset + high * stride,
        );
        let t = fracs[axis];
        v0 + t * (v1 - v0)
    }
}

impl ExponentialFunction {
    fn eval(&self, inputs: &[f32], out: &mut Vec<f32>) -> Result<(), DocsightError> {
        if inputs.len() != 1 {
            return Err(malformed(
                "PDF FunctionType 2 input count does not match Domain",
            ));
        }
        let raw = inputs[0];
        if !raw.is_finite() {
            return Err(malformed("PDF FunctionType 2 received non-finite input"));
        }
        let x = f64::from(raw.clamp(self.domain.0, self.domain.1));
        if x == 0.0 && self.n <= 0.0 {
            return Err(malformed(
                "PDF FunctionType 2 evaluated zero with non-positive exponent",
            ));
        }
        if x < 0.0 && self.n.fract() != 0.0 {
            return Err(malformed(
                "PDF FunctionType 2 evaluated negative input with fractional exponent",
            ));
        }
        let power = x.powf(self.n);
        if !power.is_finite() {
            return Err(malformed("PDF FunctionType 2 produced a non-finite result"));
        }
        out.reserve(self.c0.len());
        for (index, (&c0, &c1)) in self.c0.iter().zip(&self.c1).enumerate() {
            let raw_value = f64::from(c0) + power * (f64::from(c1) - f64::from(c0));
            if !raw_value.is_finite() {
                return Err(malformed("PDF FunctionType 2 produced a non-finite output"));
            }
            let mut value = raw_value as f32;
            if !value.is_finite() {
                return Err(malformed("PDF FunctionType 2 produced a non-finite output"));
            }
            if let Some(range) = &self.range {
                value = value.clamp(range[index].0, range[index].1);
            }
            out.push(value);
        }
        Ok(())
    }
}

impl StitchingFunction {
    fn eval(&self, inputs: &[f32], out: &mut Vec<f32>) -> Result<(), DocsightError> {
        if inputs.len() != 1 {
            return Err(malformed(
                "PDF FunctionType 3 input count does not match Domain",
            ));
        }
        let raw = inputs[0];
        if !raw.is_finite() {
            return Err(malformed("PDF FunctionType 3 received non-finite input"));
        }
        let x = raw.clamp(self.domain.0, self.domain.1);
        let mut index = 0_usize;
        while index < self.bounds.len() && x >= self.bounds[index] {
            index += 1;
        }
        let sub_min = if index == 0 {
            self.domain.0
        } else {
            self.bounds[index - 1]
        };
        let sub_max = if index == self.bounds.len() {
            self.domain.1
        } else {
            self.bounds[index]
        };
        let (emin, emax) = self.encode[index];
        let encoded = interpolate(x, sub_min, sub_max, emin, emax)?;
        self.functions[index].eval(&[encoded], out)?;
        if let Some(range) = &self.range {
            for (slot, &(rmin, rmax)) in out.iter_mut().zip(range) {
                *slot = slot.clamp(rmin, rmax);
            }
        }
        Ok(())
    }
}

impl PostScriptFunction {
    fn eval(&self, inputs: &[f32], out: &mut Vec<f32>) -> Result<(), DocsightError> {
        if inputs.len() != self.domain.len() {
            return Err(malformed(
                "PDF FunctionType 4 input count does not match Domain",
            ));
        }
        let mut stack = Vec::with_capacity(inputs.len().max(8));
        for (&raw, &(dmin, dmax)) in inputs.iter().zip(&self.domain) {
            if !raw.is_finite() {
                return Err(malformed("PDF FunctionType 4 received non-finite input"));
            }
            stack.push(PsVal::Real(f64::from(raw.clamp(dmin, dmax))));
        }
        let mut ops = 0_usize;
        eval_ps_tokens(&self.body, &mut stack, &mut ops, 0)?;
        if stack.len() != self.range.len() {
            return Err(malformed(format!(
                "PDF FunctionType 4 left {} values on stack, expected {}",
                stack.len(),
                self.range.len()
            )));
        }
        out.reserve(self.range.len());
        for (value, &(rmin, rmax)) in stack.into_iter().zip(&self.range) {
            let number = value.as_f64()? as f32;
            if !number.is_finite() {
                return Err(malformed("PDF FunctionType 4 produced a non-finite output"));
            }
            out.push(number.clamp(rmin, rmax));
        }
        Ok(())
    }
}

fn interpolate(x: f32, xmin: f32, xmax: f32, ymin: f32, ymax: f32) -> Result<f32, DocsightError> {
    let xmin = f64::from(xmin);
    let xmax = f64::from(xmax);
    let ymin = f64::from(ymin);
    let ymax = f64::from(ymax);
    let result = if xmax == xmin {
        ymin
    } else {
        ymin + (f64::from(x) - xmin) * (ymax - ymin) / (xmax - xmin)
    };
    if !result.is_finite() {
        return Err(malformed(
            "PDF function interpolation produced a non-finite value",
        ));
    }
    let narrowed = result as f32;
    if !narrowed.is_finite() {
        return Err(malformed("PDF function interpolation overflowed f32"));
    }
    Ok(narrowed)
}

fn read_sample(data: &[u8], index: usize, bits: u8) -> u32 {
    let bit_offset = index * usize::from(bits);
    match bits {
        8 => u32::from(data[index]),
        16 => {
            let byte = index * 2;
            u32::from(u16::from_be_bytes([data[byte], data[byte + 1]]))
        }
        24 => {
            let byte = index * 3;
            (u32::from(data[byte]) << 16)
                | (u32::from(data[byte + 1]) << 8)
                | u32::from(data[byte + 2])
        }
        32 => {
            let byte = index * 4;
            u32::from_be_bytes([data[byte], data[byte + 1], data[byte + 2], data[byte + 3]])
        }
        _ => {
            let mut value = 0_u32;
            for step in 0..usize::from(bits) {
                let pos = bit_offset + step;
                let bit = (data[pos / 8] >> (7 - (pos % 8))) & 1;
                value = (value << 1) | u32::from(bit);
            }
            value
        }
    }
}

fn parse_ps_program(bytes: &[u8]) -> Result<Vec<PsToken>, DocsightError> {
    let mut cursor = 0_usize;
    skip_ps_ws(bytes, &mut cursor);
    if bytes.get(cursor) != Some(&b'{') {
        return Err(malformed("PDF FunctionType 4 program must begin with '{'"));
    }
    cursor += 1;
    let tokens = parse_ps_procedure(bytes, &mut cursor, 0)?;
    skip_ps_ws(bytes, &mut cursor);
    if cursor != bytes.len() {
        return Err(malformed(
            "PDF FunctionType 4 program has trailing tokens after '}'",
        ));
    }
    Ok(tokens)
}

fn parse_ps_procedure(
    bytes: &[u8],
    cursor: &mut usize,
    depth: usize,
) -> Result<Vec<PsToken>, DocsightError> {
    if depth > MAX_PS_DEPTH {
        return Err(DocsightError::ResourceLimit {
            resource: "PDF FunctionType 4 procedure nesting depth".to_owned(),
            limit: MAX_PS_DEPTH as u64,
        });
    }
    let mut tokens = Vec::new();
    loop {
        skip_ps_ws(bytes, cursor);
        let byte = *bytes
            .get(*cursor)
            .ok_or_else(|| malformed("unterminated PDF FunctionType 4 procedure"))?;
        match byte {
            b'}' => {
                *cursor += 1;
                return Ok(tokens);
            }
            b'{' => {
                *cursor += 1;
                tokens.push(PsToken::Procedure(parse_ps_procedure(
                    bytes,
                    cursor,
                    depth + 1,
                )?));
            }
            _ => {
                let start = *cursor;
                while let Some(&ch) = bytes.get(*cursor) {
                    if matches!(ch, 0 | 9 | 10 | 12 | 13 | 32 | b'{' | b'}' | b'%') {
                        break;
                    }
                    *cursor += 1;
                }
                let word = std::str::from_utf8(&bytes[start..*cursor])
                    .map_err(|_| malformed("PDF FunctionType 4 token is not ASCII"))?;
                tokens.push(parse_ps_token(word)?);
            }
        }
    }
}

fn skip_ps_ws(bytes: &[u8], cursor: &mut usize) {
    while let Some(&byte) = bytes.get(*cursor) {
        if matches!(byte, 0 | 9 | 10 | 12 | 13 | 32) {
            *cursor += 1;
        } else if byte == b'%' {
            *cursor += 1;
            while let Some(&ch) = bytes.get(*cursor) {
                *cursor += 1;
                if matches!(ch, b'\r' | b'\n') {
                    break;
                }
            }
        } else {
            break;
        }
    }
}

fn parse_ps_token(word: &str) -> Result<PsToken, DocsightError> {
    if word == "true" {
        return Ok(PsToken::Bool(true));
    }
    if word == "false" {
        return Ok(PsToken::Bool(false));
    }
    if let Ok(op) = parse_ps_op(word) {
        return Ok(PsToken::Op(op));
    }
    if !word.contains(['.', 'e', 'E'])
        && let Ok(value) = word.parse::<i32>()
    {
        return Ok(PsToken::Int(value));
    }
    if let Ok(value) = word.parse::<f64>()
        && value.is_finite()
    {
        return Ok(PsToken::Real(value));
    }
    Err(DocsightError::UnsupportedFeature {
        feature: format!("PDF FunctionType 4 token {word}"),
    })
}

fn parse_ps_op(word: &str) -> Result<PsOp, ()> {
    Ok(match word {
        "abs" => PsOp::Abs,
        "add" => PsOp::Add,
        "and" => PsOp::And,
        "atan" => PsOp::Atan,
        "bitshift" => PsOp::Bitshift,
        "ceiling" => PsOp::Ceiling,
        "copy" => PsOp::Copy,
        "cos" => PsOp::Cos,
        "cvi" => PsOp::Cvi,
        "cvr" => PsOp::Cvr,
        "div" => PsOp::Div,
        "dup" => PsOp::Dup,
        "eq" => PsOp::Eq,
        "exch" => PsOp::Exch,
        "exp" => PsOp::Exp,
        "floor" => PsOp::Floor,
        "ge" => PsOp::Ge,
        "gt" => PsOp::Gt,
        "idiv" => PsOp::Idiv,
        "if" => PsOp::If,
        "ifelse" => PsOp::IfElse,
        "index" => PsOp::Index,
        "le" => PsOp::Le,
        "ln" => PsOp::Ln,
        "log" => PsOp::Log,
        "lt" => PsOp::Lt,
        "mod" => PsOp::Mod,
        "mul" => PsOp::Mul,
        "ne" => PsOp::Ne,
        "neg" => PsOp::Neg,
        "not" => PsOp::Not,
        "or" => PsOp::Or,
        "pop" => PsOp::Pop,
        "roll" => PsOp::Roll,
        "round" => PsOp::Round,
        "sin" => PsOp::Sin,
        "sqrt" => PsOp::Sqrt,
        "sub" => PsOp::Sub,
        "truncate" => PsOp::Truncate,
        "xor" => PsOp::Xor,
        _ => return Err(()),
    })
}

fn push_ps(stack: &mut Vec<PsVal>, value: PsVal) -> Result<(), DocsightError> {
    if stack.len() >= MAX_PS_STACK {
        return Err(DocsightError::ResourceLimit {
            resource: "PDF FunctionType 4 stack depth".to_owned(),
            limit: MAX_PS_STACK as u64,
        });
    }
    stack.push(value);
    Ok(())
}

fn pop_ps(stack: &mut Vec<PsVal>) -> Result<PsVal, DocsightError> {
    stack
        .pop()
        .ok_or_else(|| malformed("PDF FunctionType 4 stack underflow"))
}

fn eval_ps_tokens(
    tokens: &[PsToken],
    stack: &mut Vec<PsVal>,
    ops: &mut usize,
    depth: usize,
) -> Result<(), DocsightError> {
    if depth > MAX_PS_DEPTH {
        return Err(DocsightError::ResourceLimit {
            resource: "PDF FunctionType 4 procedure nesting depth".to_owned(),
            limit: MAX_PS_DEPTH as u64,
        });
    }
    let mut index = 0_usize;
    while index < tokens.len() {
        *ops = ops
            .checked_add(1)
            .ok_or_else(|| malformed("PDF FunctionType 4 operation counter overflow"))?;
        if *ops > MAX_PS_OPS {
            return Err(DocsightError::ResourceLimit {
                resource: "PDF FunctionType 4 operations".to_owned(),
                limit: MAX_PS_OPS as u64,
            });
        }
        match &tokens[index] {
            PsToken::Int(value) => {
                push_ps(stack, PsVal::Int(*value))?;
                index += 1;
            }
            PsToken::Real(value) => {
                push_ps(stack, PsVal::Real(*value))?;
                index += 1;
            }
            PsToken::Bool(value) => {
                push_ps(stack, PsVal::Bool(*value))?;
                index += 1;
            }
            PsToken::Procedure(proc_tokens) => {
                if let Some(PsToken::Op(PsOp::If)) = tokens.get(index + 1) {
                    let cond = pop_ps(stack)?.as_bool()?;
                    if cond {
                        eval_ps_tokens(proc_tokens, stack, ops, depth + 1)?;
                    }
                    index += 2;
                } else if let Some(PsToken::Procedure(else_proc)) = tokens.get(index + 1)
                    && let Some(PsToken::Op(PsOp::IfElse)) = tokens.get(index + 2)
                {
                    let cond = pop_ps(stack)?.as_bool()?;
                    if cond {
                        eval_ps_tokens(proc_tokens, stack, ops, depth + 1)?;
                    } else {
                        eval_ps_tokens(else_proc, stack, ops, depth + 1)?;
                    }
                    index += 3;
                } else {
                    return Err(DocsightError::UnsupportedFeature {
                        feature: "PDF FunctionType 4 standalone procedure".to_owned(),
                    });
                }
            }
            PsToken::Op(op) => {
                eval_ps_op(*op, stack)?;
                index += 1;
            }
        }
    }
    Ok(())
}

fn eval_ps_op(op: PsOp, stack: &mut Vec<PsVal>) -> Result<(), DocsightError> {
    match op {
        PsOp::Abs => {
            let value = pop_ps(stack)?;
            match value {
                PsVal::Int(int) => match int.checked_abs() {
                    Some(abs) => push_ps(stack, PsVal::Int(abs))?,
                    None => push_ps(stack, PsVal::Real(-f64::from(int)))?,
                },
                other => push_ps(stack, PsVal::Real(other.as_f64()?.abs()))?,
            }
        }
        PsOp::Neg => {
            let value = pop_ps(stack)?;
            match value {
                PsVal::Int(int) => match int.checked_neg() {
                    Some(negated) => push_ps(stack, PsVal::Int(negated))?,
                    None => push_ps(stack, PsVal::Real(-f64::from(int)))?,
                },
                other => push_ps(stack, PsVal::Real(-other.as_f64()?))?,
            }
        }
        PsOp::Add | PsOp::Sub | PsOp::Mul => {
            let b = pop_ps(stack)?;
            let a = pop_ps(stack)?;
            match (a, b) {
                (PsVal::Int(ia), PsVal::Int(ib)) => {
                    let checked = match op {
                        PsOp::Add => ia.checked_add(ib),
                        PsOp::Sub => ia.checked_sub(ib),
                        _ => ia.checked_mul(ib),
                    };
                    match checked {
                        Some(res) => push_ps(stack, PsVal::Int(res))?,
                        None => {
                            let fa = f64::from(ia);
                            let fb = f64::from(ib);
                            let res = match op {
                                PsOp::Add => fa + fb,
                                PsOp::Sub => fa - fb,
                                _ => fa * fb,
                            };
                            push_ps(stack, PsVal::Real(res))?;
                        }
                    }
                }
                _ => {
                    let fa = a.as_f64()?;
                    let fb = b.as_f64()?;
                    let res = match op {
                        PsOp::Add => fa + fb,
                        PsOp::Sub => fa - fb,
                        _ => fa * fb,
                    };
                    if !res.is_finite() {
                        return Err(malformed(
                            "PDF FunctionType 4 arithmetic overflowed to non-finite",
                        ));
                    }
                    push_ps(stack, PsVal::Real(res))?;
                }
            }
        }
        PsOp::Div => {
            let b = pop_ps(stack)?.as_f64()?;
            let a = pop_ps(stack)?.as_f64()?;
            if b == 0.0 {
                return Err(malformed("PDF FunctionType 4 division by zero"));
            }
            let res = a / b;
            if !res.is_finite() {
                return Err(malformed(
                    "PDF FunctionType 4 div produced non-finite value",
                ));
            }
            push_ps(stack, PsVal::Real(res))?;
        }
        PsOp::Idiv => {
            let b = pop_ps(stack)?.as_i32()?;
            let a = pop_ps(stack)?.as_i32()?;
            if b == 0 {
                return Err(malformed("PDF FunctionType 4 integer division by zero"));
            }
            let res = a
                .checked_div(b)
                .ok_or_else(|| malformed("PDF FunctionType 4 idiv overflow"))?;
            push_ps(stack, PsVal::Int(res))?;
        }
        PsOp::Mod => {
            let b = pop_ps(stack)?.as_i32()?;
            let a = pop_ps(stack)?.as_i32()?;
            if b == 0 {
                return Err(malformed("PDF FunctionType 4 modulo by zero"));
            }
            let res = a
                .checked_rem(b)
                .ok_or_else(|| malformed("PDF FunctionType 4 mod overflow"))?;
            push_ps(stack, PsVal::Int(res))?;
        }
        PsOp::Atan => {
            let den = pop_ps(stack)?.as_f64()?;
            let num = pop_ps(stack)?.as_f64()?;
            if num == 0.0 && den == 0.0 {
                return Err(malformed("PDF FunctionType 4 atan(0, 0) is undefined"));
            }
            let mut angle = num.atan2(den).to_degrees();
            if angle < 0.0 {
                angle += 360.0;
            }
            push_ps(stack, PsVal::Real(angle))?;
        }
        PsOp::Cos => {
            let deg = pop_ps(stack)?.as_f64()?;
            push_ps(stack, PsVal::Real(deg.to_radians().cos()))?;
        }
        PsOp::Sin => {
            let deg = pop_ps(stack)?.as_f64()?;
            push_ps(stack, PsVal::Real(deg.to_radians().sin()))?;
        }
        PsOp::Sqrt => {
            let value = pop_ps(stack)?.as_f64()?;
            if value < 0.0 {
                return Err(malformed("PDF FunctionType 4 sqrt of negative value"));
            }
            push_ps(stack, PsVal::Real(value.sqrt()))?;
        }
        PsOp::Exp => {
            let exponent = pop_ps(stack)?.as_f64()?;
            let base = pop_ps(stack)?.as_f64()?;
            let res = base.powf(exponent);
            if !res.is_finite() {
                return Err(malformed(
                    "PDF FunctionType 4 exp produced non-finite value",
                ));
            }
            push_ps(stack, PsVal::Real(res))?;
        }
        PsOp::Ln => {
            let value = pop_ps(stack)?.as_f64()?;
            if value <= 0.0 {
                return Err(malformed("PDF FunctionType 4 ln of non-positive value"));
            }
            push_ps(stack, PsVal::Real(value.ln()))?;
        }
        PsOp::Log => {
            let value = pop_ps(stack)?.as_f64()?;
            if value <= 0.0 {
                return Err(malformed("PDF FunctionType 4 log of non-positive value"));
            }
            push_ps(stack, PsVal::Real(value.log10()))?;
        }
        PsOp::Ceiling => {
            let value = pop_ps(stack)?;
            match value {
                PsVal::Int(int) => push_ps(stack, PsVal::Int(int))?,
                other => push_ps(stack, PsVal::Real(other.as_f64()?.ceil()))?,
            }
        }
        PsOp::Floor => {
            let value = pop_ps(stack)?;
            match value {
                PsVal::Int(int) => push_ps(stack, PsVal::Int(int))?,
                other => push_ps(stack, PsVal::Real(other.as_f64()?.floor()))?,
            }
        }
        PsOp::Round => {
            let value = pop_ps(stack)?;
            match value {
                PsVal::Int(int) => push_ps(stack, PsVal::Int(int))?,
                other => push_ps(stack, PsVal::Real((other.as_f64()? + 0.5).floor()))?,
            }
        }
        PsOp::Truncate => {
            let value = pop_ps(stack)?;
            match value {
                PsVal::Int(int) => push_ps(stack, PsVal::Int(int))?,
                other => push_ps(stack, PsVal::Real(other.as_f64()?.trunc()))?,
            }
        }
        PsOp::Cvi => {
            let value = pop_ps(stack)?.as_f64()?.trunc();
            if value < f64::from(i32::MIN) || value > f64::from(i32::MAX) {
                return Err(malformed("PDF FunctionType 4 cvi overflow"));
            }
            push_ps(stack, PsVal::Int(value as i32))?;
        }
        PsOp::Cvr => {
            let value = pop_ps(stack)?.as_f64()?;
            push_ps(stack, PsVal::Real(value))?;
        }
        PsOp::Eq | PsOp::Ne => {
            let b = pop_ps(stack)?;
            let a = pop_ps(stack)?;
            let equal = match (a, b) {
                (PsVal::Bool(ab), PsVal::Bool(bb)) => ab == bb,
                (PsVal::Int(ai), PsVal::Int(bi)) => ai == bi,
                _ => a.as_f64()? == b.as_f64()?,
            };
            push_ps(
                stack,
                PsVal::Bool(if matches!(op, PsOp::Eq) {
                    equal
                } else {
                    !equal
                }),
            )?;
        }
        PsOp::Ge | PsOp::Gt | PsOp::Le | PsOp::Lt => {
            let b = pop_ps(stack)?.as_f64()?;
            let a = pop_ps(stack)?.as_f64()?;
            let res = match op {
                PsOp::Ge => a >= b,
                PsOp::Gt => a > b,
                PsOp::Le => a <= b,
                _ => a < b,
            };
            push_ps(stack, PsVal::Bool(res))?;
        }
        PsOp::And | PsOp::Or | PsOp::Xor => {
            let b = pop_ps(stack)?;
            let a = pop_ps(stack)?;
            match (a, b) {
                (PsVal::Bool(ab), PsVal::Bool(bb)) => {
                    let res = match op {
                        PsOp::And => ab && bb,
                        PsOp::Or => ab || bb,
                        _ => ab ^ bb,
                    };
                    push_ps(stack, PsVal::Bool(res))?;
                }
                (PsVal::Int(ai), PsVal::Int(bi)) => {
                    let res = match op {
                        PsOp::And => ai & bi,
                        PsOp::Or => ai | bi,
                        _ => ai ^ bi,
                    };
                    push_ps(stack, PsVal::Int(res))?;
                }
                _ => {
                    return Err(malformed(
                        "PDF FunctionType 4 logical operator received mismatched types",
                    ));
                }
            }
        }
        PsOp::Not => match pop_ps(stack)? {
            PsVal::Bool(value) => push_ps(stack, PsVal::Bool(!value))?,
            PsVal::Int(value) => push_ps(stack, PsVal::Int(!value))?,
            PsVal::Real(_) => {
                return Err(malformed("PDF FunctionType 4 not expected bool or int"));
            }
        },
        PsOp::Bitshift => {
            let shift = pop_ps(stack)?.as_i32()?;
            let value = pop_ps(stack)?.as_i32()? as u32;
            let res = if shift >= 32 || shift <= -32 {
                0
            } else if shift >= 0 {
                value << shift
            } else {
                value >> (-shift)
            };
            push_ps(stack, PsVal::Int(res as i32))?;
        }
        PsOp::Pop => {
            let _ = pop_ps(stack)?;
        }
        PsOp::Dup => {
            let top = *stack
                .last()
                .ok_or_else(|| malformed("PDF FunctionType 4 stack underflow"))?;
            push_ps(stack, top)?;
        }
        PsOp::Exch => {
            let len = stack.len();
            if len < 2 {
                return Err(malformed("PDF FunctionType 4 stack underflow"));
            }
            stack.swap(len - 1, len - 2);
        }
        PsOp::Copy => {
            let raw = pop_ps(stack)?.as_i32()?;
            let count = usize::try_from(raw)
                .map_err(|_| malformed("PDF FunctionType 4 copy count is negative"))?;
            if count > stack.len() {
                return Err(malformed("PDF FunctionType 4 copy underflow"));
            }
            if stack.len().saturating_add(count) > MAX_PS_STACK {
                return Err(DocsightError::ResourceLimit {
                    resource: "PDF FunctionType 4 stack depth".to_owned(),
                    limit: MAX_PS_STACK as u64,
                });
            }
            let start = stack.len() - count;
            for offset in 0..count {
                let value = stack[start + offset];
                stack.push(value);
            }
        }
        PsOp::Index => {
            let raw = pop_ps(stack)?.as_i32()?;
            let idx = usize::try_from(raw)
                .map_err(|_| malformed("PDF FunctionType 4 index is negative"))?;
            if idx >= stack.len() {
                return Err(malformed("PDF FunctionType 4 index underflow"));
            }
            let value = stack[stack.len() - 1 - idx];
            push_ps(stack, value)?;
        }
        PsOp::Roll => {
            let shift = pop_ps(stack)?.as_i32()?;
            let count = usize::try_from(pop_ps(stack)?.as_i32()?)
                .map_err(|_| malformed("PDF FunctionType 4 roll count is negative"))?;
            if count > stack.len() {
                return Err(malformed("PDF FunctionType 4 roll underflow"));
            }
            if count > 0 {
                let len = stack.len();
                let window = &mut stack[len - count..];
                let count_i64 = count as i64;
                let normalized = ((i64::from(shift) % count_i64) + count_i64) % count_i64;
                window.rotate_right(normalized as usize);
            }
        }
        PsOp::If | PsOp::IfElse => {
            return Err(malformed(
                "PDF FunctionType 4 conditional missing procedure operands",
            ));
        }
    }
    Ok(())
}

fn required_array(
    dict: &BTreeMap<String, Value>,
    key: &str,
    resolve: &impl Fn(&Value) -> Result<Value, DocsightError>,
) -> Result<Vec<Value>, DocsightError> {
    let value = dict
        .get(key)
        .ok_or_else(|| malformed(format!("PDF function is missing {key}")))?;
    match resolve(value)? {
        Value::Array(items) => Ok(items),
        _ => Err(malformed(format!("PDF function {key} must be an array"))),
    }
}

fn required_numbers(
    dict: &BTreeMap<String, Value>,
    key: &str,
    resolve: &impl Fn(&Value) -> Result<Value, DocsightError>,
) -> Result<Vec<f32>, DocsightError> {
    let items = required_array(dict, key, resolve)?;
    let mut numbers = Vec::with_capacity(items.len());
    for item in &items {
        numbers.push(pdf_real(&resolve(item)?, key)?);
    }
    Ok(numbers)
}

fn required_pairs(
    dict: &BTreeMap<String, Value>,
    key: &str,
    resolve: &impl Fn(&Value) -> Result<Value, DocsightError>,
) -> Result<Vec<(f32, f32)>, DocsightError> {
    parse_pairs(dict, key, resolve, false)
}

fn required_unrestricted_pairs(
    dict: &BTreeMap<String, Value>,
    key: &str,
    resolve: &impl Fn(&Value) -> Result<Value, DocsightError>,
) -> Result<Vec<(f32, f32)>, DocsightError> {
    parse_pairs(dict, key, resolve, true)
}

fn parse_pairs(
    dict: &BTreeMap<String, Value>,
    key: &str,
    resolve: &impl Fn(&Value) -> Result<Value, DocsightError>,
    allow_reversed: bool,
) -> Result<Vec<(f32, f32)>, DocsightError> {
    let numbers = required_numbers(dict, key, resolve)?;
    if numbers.is_empty() || !numbers.len().is_multiple_of(2) {
        return Err(malformed(format!(
            "PDF function {key} must contain a non-empty even number of entries"
        )));
    }
    let mut pairs = Vec::with_capacity(numbers.len() / 2);
    for chunk in numbers.chunks_exact(2) {
        if !allow_reversed && chunk[0] > chunk[1] {
            return Err(malformed(format!(
                "PDF function {key} range must not be reversed"
            )));
        }
        pairs.push((chunk[0], chunk[1]));
    }
    Ok(pairs)
}

fn pdf_real(value: &Value, key: &str) -> Result<f32, DocsightError> {
    let number = match value {
        Value::Int(int) => *int as f32,
        Value::Real(real) => *real,
        _ => {
            return Err(malformed(format!(
                "PDF function {key} entries must be numbers"
            )));
        }
    };
    if !number.is_finite() {
        return Err(malformed(format!(
            "PDF function {key} contains a non-finite number"
        )));
    }
    Ok(number)
}

#[cfg(test)]
mod tests {
    use super::{MAX_SAMPLED_DIMENSIONS, PdfFunction};
    use crate::syntax::{StreamData, StreamValue, Value};
    use docsight_core::DocsightError;
    use std::collections::BTreeMap;

    fn identity_resolve(value: &Value) -> Result<Value, DocsightError> {
        Ok(value.clone())
    }

    fn raw_stream(stream: &StreamValue) -> Result<Vec<u8>, DocsightError> {
        match &stream.data {
            StreamData::Owned(bytes) => Ok(bytes.clone()),
            StreamData::Source { .. } => Ok(Vec::new()),
        }
    }

    fn num_array(values: &[f32]) -> Value {
        Value::Array(values.iter().map(|&v| Value::Real(v)).collect())
    }

    fn int_array(values: &[i64]) -> Value {
        Value::Array(values.iter().map(|&v| Value::Int(v)).collect())
    }

    fn stream_value(dict: BTreeMap<String, Value>, raw: Vec<u8>) -> Value {
        Value::Stream(StreamValue {
            dict,
            data: StreamData::Owned(raw),
            decrypt_ref: None,
        })
    }

    #[test]
    fn postscript_abs_handles_i32_min_without_panic() -> Result<(), DocsightError> {
        let mut dict = BTreeMap::new();
        dict.insert("FunctionType".to_owned(), Value::Int(4));
        dict.insert("Domain".to_owned(), num_array(&[0.0, 1.0]));
        dict.insert("Range".to_owned(), num_array(&[0.0, 3_000_000_000.0]));
        let func = PdfFunction::parse(
            &stream_value(dict, b"{ pop -2147483648 abs }".to_vec()),
            &identity_resolve,
            &raw_stream,
        )?;
        let mut out = Vec::new();
        func.eval(&[0.5], &mut out)?;
        assert_eq!(out, vec![2_147_483_648.0]);
        Ok(())
    }

    #[test]
    fn sampled_allows_reversed_encode_and_decode_but_rejects_reversed_domain_or_range()
    -> Result<(), DocsightError> {
        let mut dict = BTreeMap::new();
        dict.insert("FunctionType".to_owned(), Value::Int(0));
        dict.insert("Domain".to_owned(), num_array(&[0.0, 1.0]));
        dict.insert("Range".to_owned(), num_array(&[0.0, 1.0]));
        dict.insert("Size".to_owned(), int_array(&[2]));
        dict.insert("BitsPerSample".to_owned(), Value::Int(8));
        dict.insert("Decode".to_owned(), num_array(&[1.0, 0.0]));
        let func = PdfFunction::parse(
            &stream_value(dict.clone(), vec![0, 255]),
            &identity_resolve,
            &raw_stream,
        )?;
        let mut out = Vec::new();
        func.eval(&[0.0], &mut out)?;
        assert_eq!(out, vec![1.0]);
        func.eval(&[1.0], &mut out)?;
        assert_eq!(out, vec![0.0]);

        let mut enc_dict = dict;
        enc_dict.insert("Encode".to_owned(), num_array(&[1.0, 0.0]));
        let enc_func = PdfFunction::parse(
            &stream_value(enc_dict, vec![0, 255]),
            &identity_resolve,
            &raw_stream,
        )?;
        enc_func.eval(&[0.0], &mut out)?;
        assert_eq!(out, vec![0.0]);
        enc_func.eval(&[1.0], &mut out)?;
        assert_eq!(out, vec![1.0]);

        let mut bad_domain = BTreeMap::new();
        bad_domain.insert("FunctionType".to_owned(), Value::Int(0));
        bad_domain.insert("Domain".to_owned(), num_array(&[1.0, 0.0]));
        bad_domain.insert("Range".to_owned(), num_array(&[0.0, 1.0]));
        bad_domain.insert("Size".to_owned(), int_array(&[2]));
        bad_domain.insert("BitsPerSample".to_owned(), Value::Int(8));
        assert!(matches!(
            PdfFunction::parse(
                &stream_value(bad_domain, vec![0, 255]),
                &identity_resolve,
                &raw_stream,
            ),
            Err(DocsightError::MalformedDocument { .. })
        ));

        let mut bad_range = BTreeMap::new();
        bad_range.insert("FunctionType".to_owned(), Value::Int(0));
        bad_range.insert("Domain".to_owned(), num_array(&[0.0, 1.0]));
        bad_range.insert("Range".to_owned(), num_array(&[1.0, 0.0]));
        bad_range.insert("Size".to_owned(), int_array(&[2]));
        bad_range.insert("BitsPerSample".to_owned(), Value::Int(8));
        assert!(matches!(
            PdfFunction::parse(
                &stream_value(bad_range, vec![0, 255]),
                &identity_resolve,
                &raw_stream,
            ),
            Err(DocsightError::MalformedDocument { .. })
        ));
        Ok(())
    }

    #[test]
    fn extreme_finite_bounds_compute_in_f64_without_nan_or_inf() -> Result<(), DocsightError> {
        let mut sampled_dict = BTreeMap::new();
        sampled_dict.insert("FunctionType".to_owned(), Value::Int(0));
        sampled_dict.insert("Domain".to_owned(), num_array(&[0.0, 1.0]));
        sampled_dict.insert("Range".to_owned(), num_array(&[-1.0, 1.0]));
        sampled_dict.insert("Size".to_owned(), int_array(&[2]));
        sampled_dict.insert("BitsPerSample".to_owned(), Value::Int(8));
        sampled_dict.insert("Decode".to_owned(), num_array(&[-3.0e38, 3.0e38]));
        let sampled = PdfFunction::parse(
            &stream_value(sampled_dict, vec![0, 255]),
            &identity_resolve,
            &raw_stream,
        )?;
        let mut out = Vec::new();
        sampled.eval(&[0.5], &mut out)?;
        assert!(out[0].is_finite());

        let mut exp_dict = BTreeMap::new();
        exp_dict.insert("FunctionType".to_owned(), Value::Int(2));
        exp_dict.insert("Domain".to_owned(), num_array(&[0.0, 1.0]));
        exp_dict.insert("Range".to_owned(), num_array(&[-1.0, 1.0]));
        exp_dict.insert("C0".to_owned(), num_array(&[-3.0e38]));
        exp_dict.insert("C1".to_owned(), num_array(&[3.0e38]));
        exp_dict.insert("N".to_owned(), Value::Real(1.0));
        let exp = PdfFunction::parse(&Value::Dict(exp_dict), &identity_resolve, &raw_stream)?;
        exp.eval(&[0.5], &mut out)?;
        assert_eq!(out, vec![0.0]);
        Ok(())
    }

    #[test]
    fn sampled_rejects_excessive_input_dimensions() {
        let dims = MAX_SAMPLED_DIMENSIONS + 1;
        let mut domain = Vec::with_capacity(dims * 2);
        let mut size = Vec::with_capacity(dims);
        for _ in 0..dims {
            domain.push(0.0);
            domain.push(1.0);
            size.push(2);
        }
        let mut dict = BTreeMap::new();
        dict.insert("FunctionType".to_owned(), Value::Int(0));
        dict.insert("Domain".to_owned(), num_array(&domain));
        dict.insert("Range".to_owned(), num_array(&[0.0, 1.0]));
        dict.insert("Size".to_owned(), int_array(&size));
        dict.insert("BitsPerSample".to_owned(), Value::Int(8));
        assert!(matches!(
            PdfFunction::parse(
                &stream_value(dict, vec![0; 1 << dims]),
                &identity_resolve,
                &raw_stream,
            ),
            Err(DocsightError::ResourceLimit { .. })
        ));
    }
}
