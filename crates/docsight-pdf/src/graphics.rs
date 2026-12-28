use crate::content::{
    ClipArena, Color, DisplayCommand, Matrix, OutlineArena, PageTransform, TextRun,
};
use crate::function::PdfFunction;
use crate::images::ImageColorSpace;
use crate::syntax::Value;
use docsight_core::DocsightError;

#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) enum BlendMode {
    #[default]
    Normal,
    Multiply,
    Screen,
    Overlay,
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) enum SoftMaskSubtype {
    Alpha,
    Luminosity,
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct SoftMaskId(pub u32);

#[derive(Clone, Debug)]
pub(crate) struct RawSoftMask {
    pub subtype: SoftMaskSubtype,
    pub group: Value,
    pub backdrop: Option<Vec<f32>>,
    pub transfer: Option<Value>,
}

#[derive(Clone, Debug)]
pub(crate) enum SoftMaskEntry {
    None,
    Valid(RawSoftMask),
    Unsupported,
}

#[derive(Clone, Debug)]
pub(crate) struct SoftMaskSpec {
    pub subtype: SoftMaskSubtype,
    pub commands: Vec<DisplayCommand>,
    pub text_runs: Vec<TextRun>,
    pub backdrop_rgb: [u8; 3],
    pub transfer: Option<PdfFunction>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct SoftMaskArena {
    entries: Vec<SoftMaskSpec>,
}

impl SoftMaskArena {
    pub(crate) fn push(&mut self, spec: SoftMaskSpec) -> Result<SoftMaskId, DocsightError> {
        let raw_id =
            u32::try_from(self.entries.len()).map_err(|_| DocsightError::ResourceLimit {
                resource: "PDF soft mask entries".to_owned(),
                limit: u64::from(u32::MAX),
            })?;
        self.entries.push(spec);
        Ok(SoftMaskId(raw_id))
    }

    pub(crate) fn get(&self, id: SoftMaskId) -> Option<&SoftMaskSpec> {
        self.entries.get(id.0 as usize)
    }

    pub(crate) fn approx_bytes(&self) -> usize {
        self.entries.iter().fold(0_usize, |acc, spec| {
            acc.saturating_add(std::mem::size_of::<SoftMaskSpec>())
                .saturating_add(
                    spec.commands
                        .len()
                        .saturating_mul(std::mem::size_of::<DisplayCommand>()),
                )
                .saturating_add(
                    spec.text_runs
                        .len()
                        .saturating_mul(std::mem::size_of::<TextRun>()),
                )
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct ShadingId(pub u32);

#[derive(Clone, Debug)]
pub(crate) enum ShadingFunction {
    Single(PdfFunction),
    Components(Vec<PdfFunction>),
}

impl ShadingFunction {
    pub(crate) fn eval_inputs(
        &self,
        inputs: &[f32],
        scratch: &mut Vec<f32>,
        out: &mut Vec<f32>,
    ) -> Result<(), DocsightError> {
        out.clear();
        match self {
            Self::Single(func) => func.eval(inputs, out),
            Self::Components(funcs) => {
                out.reserve(funcs.len());
                for func in funcs {
                    func.eval(inputs, scratch)?;
                    let value = scratch.first().copied().ok_or_else(|| {
                        DocsightError::MalformedDocument {
                            message: "PDF shading component function produced no output".to_owned(),
                        }
                    })?;
                    out.push(value);
                }
                Ok(())
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum ShadingGeometry {
    FunctionBased {
        inv_matrix: [f64; 6],
        domain: [f64; 4],
    },
    Axial {
        x0: f64,
        y0: f64,
        x1: f64,
        y1: f64,
    },
    Radial {
        x0: f64,
        y0: f64,
        r0: f64,
        x1: f64,
        y1: f64,
        r1: f64,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct ShadingSpec {
    pub geometry: ShadingGeometry,
    pub domain: [f64; 2],
    pub extend: [bool; 2],
    pub function: ShadingFunction,
    pub color_space: ImageColorSpace,
    pub bbox: Option<[f64; 4]>,
    pub background: Option<Color>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ShadingArena {
    entries: Vec<ShadingSpec>,
}

impl ShadingArena {
    pub(crate) fn push(&mut self, spec: ShadingSpec) -> Result<ShadingId, DocsightError> {
        let raw_id =
            u32::try_from(self.entries.len()).map_err(|_| DocsightError::ResourceLimit {
                resource: "PDF shading entries".to_owned(),
                limit: u64::from(u32::MAX),
            })?;
        self.entries.push(spec);
        Ok(ShadingId(raw_id))
    }

    pub(crate) fn get(&self, id: ShadingId) -> Option<&ShadingSpec> {
        self.entries.get(id.0 as usize)
    }

    pub(crate) fn approx_bytes(&self) -> usize {
        self.entries
            .len()
            .saturating_mul(std::mem::size_of::<ShadingSpec>())
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct PatternId(pub u32);

#[derive(Clone, Debug)]
pub(crate) struct TiledPattern {
    pub bbox: [f64; 4],
    pub x_step: f64,
    pub y_step: f64,
    pub matrix: Matrix,
    pub page_transform: PageTransform,
    pub commands: Vec<DisplayCommand>,
    pub text_runs: Vec<TextRun>,
}

#[derive(Clone, Debug)]
pub(crate) struct ShadingPattern {
    pub shading: ShadingSpec,
    pub inv_matrix: [f64; 6],
    pub page_transform: PageTransform,
    pub alpha: f32,
}

#[derive(Clone, Debug)]
pub(crate) enum PatternEntry {
    Tiled(TiledPattern),
    Shading(Box<ShadingPattern>),
}

#[derive(Clone, Debug, Default)]
pub(crate) struct PatternArena {
    entries: Vec<PatternEntry>,
}

impl PatternArena {
    pub(crate) fn push(&mut self, pattern: PatternEntry) -> Result<PatternId, DocsightError> {
        let raw_id =
            u32::try_from(self.entries.len()).map_err(|_| DocsightError::ResourceLimit {
                resource: "PDF pattern entries".to_owned(),
                limit: u64::from(u32::MAX),
            })?;
        self.entries.push(pattern);
        Ok(PatternId(raw_id))
    }

    pub(crate) fn get(&self, id: PatternId) -> Option<&PatternEntry> {
        self.entries.get(id.0 as usize)
    }

    pub(crate) fn approx_bytes(&self) -> usize {
        self.entries.iter().fold(0_usize, |acc, entry| match entry {
            PatternEntry::Tiled(pat) => acc
                .saturating_add(std::mem::size_of::<PatternEntry>())
                .saturating_add(
                    pat.commands
                        .len()
                        .saturating_mul(std::mem::size_of::<DisplayCommand>()),
                )
                .saturating_add(
                    pat.text_runs
                        .len()
                        .saturating_mul(std::mem::size_of::<TextRun>()),
                ),
            PatternEntry::Shading(_) => acc
                .saturating_add(std::mem::size_of::<PatternEntry>())
                .saturating_add(std::mem::size_of::<ShadingPattern>()),
        })
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ParseArenas {
    pub clip_arena: ClipArena,
    pub outline_arena: OutlineArena,
    pub shading_arena: ShadingArena,
    pub pattern_arena: PatternArena,
    pub soft_mask_arena: SoftMaskArena,
    pub next_artifact_watermark_group: u32,
}

impl ParseArenas {
    pub(crate) fn approx_bytes(&self) -> usize {
        self.shading_arena
            .approx_bytes()
            .saturating_add(self.pattern_arena.approx_bytes())
            .saturating_add(self.soft_mask_arena.approx_bytes())
    }
}

pub(crate) enum ColorSpaceResolution {
    Resolved(ImageColorSpace, bool),
    Pattern(Option<ImageColorSpace>, bool),
    Unsupported,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum SoftMaskResolution {
    Resolved(SoftMaskId),
    Unsupported,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum ShadingResolution {
    Resolved(ShadingId),
    Unsupported,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum PatternResolution {
    Resolved(PatternId),
    Recursive,
    Unsupported,
}
