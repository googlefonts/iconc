//! Zero-disk `fontir::source::Source` backed by pre-lowered in-memory master outlines.

pub(crate) mod metadata;

use crate::error::{Error as IconError, Result as IconResult};
use crate::masters::DesignSpace;
use crate::outline::Outline;
use crate::space::{FontSpace, to_ir_axes};
use fontdrasil::coords::NormalizedLocation;
use fontdrasil::orchestration::{Access, AccessBuilder, Work};
use fontdrasil::types::{Axes, GlyphName};
use fontir::error::{BadGlyph, Error};
use fontir::ir::{
    self, FeatureSources, FeaturesSource, GlobalMetrics, GlyphAnchors, GlyphOrder,
    KerningLocations, PreliminaryGdefCategories, StaticMetadata,
};
use fontir::orchestration::{Context, IrWork, WorkId};
use fontir::source::Source;
use glyphs_reader::{Font, FontMaster};
use metadata::{
    build_global_metrics, build_glyph_order, build_static_metadata, default_design_location,
};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

/// Shared glyph outlines indexed by source glyph order index, for each authored master.
pub(crate) type MasterGlyphPool = HashMap<usize, Vec<Option<Outline>>>;

/// Lightweight per-variant glyph descriptor referencing an entry in the shared `MasterGlyphPool`.
#[derive(Clone, Debug)]
pub(crate) struct InMemoryGlyphSpec {
    pub glyph_name: GlyphName,
    pub orig_glyph_idx: usize,
    pub export: bool,
    pub codepoints: HashSet<u32>,
}

/// Zero-disk `fontir::source::Source` pre-built once from a [`FontSpace`] and
/// [`glyphs_reader::Font`], sharing pre-lowered `BezPath` master outlines across targets.
#[derive(Debug)]
pub(crate) struct InMemoryFontSource {
    static_metadata: Mutex<Option<(StaticMetadata, GlyphOrder)>>,
    global_metrics: Mutex<Option<GlobalMetrics>>,
    features: Mutex<Option<FeatureSources>>,
    glyph_specs: Mutex<Option<Vec<InMemoryGlyphSpec>>>,
    design_space: Arc<DesignSpace>,
    glyph_pool: Arc<MasterGlyphPool>,
    master_norm_locs: Arc<[(usize, NormalizedLocation)]>,
}

pub(super) struct ResolvedSource<'a> {
    pub(super) pool_idx: usize,
    pub(super) style_name: &'a str,
    pub(super) master: &'a FontMaster,
    pub(super) nloc: NormalizedLocation,
    is_default: bool,
}

/// Inputs used to construct an [`InMemoryFontSource`].
pub(crate) struct FontSourceBuildArgs<'a> {
    pub source: &'a Font,
    pub diag_path: &'a Path,
    pub family_name_override: Option<&'a str>,
    pub space: &'a FontSpace,
    pub design_space: Arc<DesignSpace>,
    pub master_order: &'a [usize],
    pub total_masters: usize,
    pub glyph_pool: Arc<MasterGlyphPool>,
    pub glyph_specs: Vec<InMemoryGlyphSpec>,
    pub fea_content: String,
}

impl InMemoryFontSource {
    pub(crate) fn try_new(args: FontSourceBuildArgs<'_>) -> IconResult<Self> {
        let FontSourceBuildArgs {
            source,
            diag_path,
            family_name_override,
            space,
            design_space,
            master_order,
            total_masters,
            glyph_pool,
            glyph_specs,
            fea_content,
        } = args;
        validate_units_per_em(source.units_per_em, diag_path)?;
        let template_master = master_order
            .first()
            .and_then(|&idx| source.masters.get(idx))
            .ok_or_else(|| IconError::InvalidSource("Source has zero masters".into()))?;

        let wrap_ir = |err: Error| IconError::Fontc(format!("{}: {err}", diag_path.display()));
        let axes = to_ir_axes(&space.axes).map_err(wrap_ir)?;
        let (resolved, default_idx) = resolve_sources(
            source,
            space,
            &axes,
            master_order,
            total_masters,
            template_master,
        )
        .map_err(wrap_ir)?;

        let static_metadata = build_static_metadata(
            source,
            family_name_override,
            space,
            axes,
            &resolved,
            &resolved[default_idx],
        )
        .map_err(wrap_ir)?;
        let global_metrics =
            build_global_metrics(source, &resolved, master_order.len(), &static_metadata.axes)
                .map_err(wrap_ir)?;
        let glyph_order = build_glyph_order(&source.glyph_order, &glyph_specs);
        let features = if fea_content.is_empty() {
            FeatureSources::default()
        } else {
            FeatureSources::single(FeaturesSource::from_string(fea_content))
        };
        let master_norm_locs: Arc<[(usize, NormalizedLocation)]> =
            resolved.into_iter().map(|r| (r.pool_idx, r.nloc)).collect();

        Ok(Self {
            static_metadata: Mutex::new(Some((static_metadata, glyph_order))),
            global_metrics: Mutex::new(Some(global_metrics)),
            features: Mutex::new(Some(features)),
            glyph_specs: Mutex::new(Some(glyph_specs)),
            design_space,
            glyph_pool,
            master_norm_locs,
        })
    }
}

impl Source for InMemoryFontSource {
    fn create_static_metadata_work(&self) -> Result<Box<IrWork>, Error> {
        let payload = take_once(&self.static_metadata, "static metadata")?;
        Ok(Box::new(SourceWork::StaticMetadata(Box::new(Mutex::new(
            Some(payload),
        )))))
    }

    fn create_global_metric_work(&self) -> Result<Box<IrWork>, Error> {
        let metrics = take_once(&self.global_metrics, "global metrics")?;
        Ok(Box::new(SourceWork::GlobalMetrics(Mutex::new(Some(
            metrics,
        )))))
    }

    fn create_feature_ir_work(&self) -> Result<Box<IrWork>, Error> {
        let features = take_once(&self.features, "features")?;
        Ok(Box::new(SourceWork::Features(Mutex::new(Some(features)))))
    }

    fn create_kerning_locations_ir_work(&self) -> Result<Box<IrWork>, Error> {
        Ok(Box::new(SourceWork::EmptyKerningLocations))
    }

    fn create_kerning_instance_ir_work(
        &self,
        _at: NormalizedLocation,
    ) -> Result<Box<IrWork>, Error> {
        Err(Error::InvalidEntry(
            "kerning instance",
            "unexpected for icon font".into(),
        ))
    }

    fn create_glyph_ir_work(&self) -> Result<Vec<Box<IrWork>>, Error> {
        let specs = take_once(&self.glyph_specs, "glyph specs")?;
        Ok(specs
            .into_iter()
            .map(|spec| {
                Box::new(InMemoryGlyphIrWork {
                    glyph_name: spec.glyph_name,
                    orig_glyph_idx: spec.orig_glyph_idx,
                    export: spec.export,
                    codepoints: Mutex::new(Some(spec.codepoints)),
                    design_space: Arc::clone(&self.design_space),
                    glyph_pool: Arc::clone(&self.glyph_pool),
                    master_norm_locs: Arc::clone(&self.master_norm_locs),
                }) as Box<IrWork>
            })
            .collect())
    }

    fn create_color_palette_work(&self) -> Result<Box<IrWork>, Error> {
        Ok(Box::new(SourceWork::Noop(WorkId::ColorPalettes)))
    }

    fn create_color_glyphs_work(&self) -> Result<Box<IrWork>, Error> {
        Ok(Box::new(SourceWork::Noop(WorkId::PaintGraph)))
    }
}

#[derive(Debug)]
enum SourceWork {
    StaticMetadata(Box<Mutex<Option<(StaticMetadata, GlyphOrder)>>>),
    GlobalMetrics(Mutex<Option<GlobalMetrics>>),
    Features(Mutex<Option<FeatureSources>>),
    EmptyKerningLocations,
    Noop(WorkId),
}

impl Work<Context, WorkId, Error> for SourceWork {
    fn id(&self) -> WorkId {
        match self {
            Self::StaticMetadata(_) => WorkId::StaticMetadata,
            Self::GlobalMetrics(_) => WorkId::GlobalMetrics,
            Self::Features(_) => WorkId::Features,
            Self::EmptyKerningLocations => WorkId::KerningLocations,
            Self::Noop(id) => id.clone(),
        }
    }

    fn also_completes(&self) -> Vec<WorkId> {
        match self {
            Self::StaticMetadata(_) => {
                vec![
                    WorkId::PreliminaryGlyphOrder,
                    WorkId::PreliminaryGdefCategories,
                ]
            }
            _ => Vec::new(),
        }
    }

    fn read_access(&self) -> Access<WorkId> {
        match self {
            Self::Noop(WorkId::PaintGraph) => AccessBuilder::new()
                .variant(WorkId::ColorPalettes)
                .variant(WorkId::PreliminaryGlyphOrder)
                .build(),
            _ => Access::None,
        }
    }

    fn exec(&self, context: &Context) -> Result<(), Error> {
        match self {
            Self::StaticMetadata(slot) => {
                let (static_metadata, glyph_order) = take_once(slot, "static metadata")?;
                context.preliminary_glyph_order.set(glyph_order);
                context.static_metadata.set(static_metadata);
                context
                    .preliminary_gdef_categories
                    .set(PreliminaryGdefCategories::default());
            }
            Self::GlobalMetrics(slot) => {
                context
                    .global_metrics
                    .set(take_once(slot, "global metrics")?);
            }
            Self::Features(slot) => {
                context.features.set(take_once(slot, "features")?);
            }
            Self::EmptyKerningLocations => {
                context.kerning_locations.set(KerningLocations::default());
            }
            Self::Noop(_) => {}
        }
        Ok(())
    }
}

#[derive(Debug)]
struct InMemoryGlyphIrWork {
    glyph_name: GlyphName,
    orig_glyph_idx: usize,
    export: bool,
    codepoints: Mutex<Option<HashSet<u32>>>,
    design_space: Arc<DesignSpace>,
    glyph_pool: Arc<MasterGlyphPool>,
    master_norm_locs: Arc<[(usize, NormalizedLocation)]>,
}

impl Work<Context, WorkId, Error> for InMemoryGlyphIrWork {
    fn id(&self) -> WorkId {
        WorkId::Glyph(self.glyph_name.clone())
    }

    fn also_completes(&self) -> Vec<WorkId> {
        vec![WorkId::Anchor(self.glyph_name.clone())]
    }

    fn exec(&self, context: &Context) -> Result<(), Error> {
        let mut builder = ir::GlyphBuilder::new(self.glyph_name.clone());
        builder.emit_to_binary = self.export;
        builder.codepoints = take_once(&self.codepoints, "glyph codepoints")?;
        let pool_masters = &self.glyph_pool[&self.orig_glyph_idx];
        for (pool_idx, norm_loc) in self.master_norm_locs.iter() {
            let weights = &self.design_space.masters[*pool_idx].weights;
            if let Some(outline) = Outline::blend(pool_masters, weights) {
                let instance = outline
                    .to_ir()
                    .map_err(|e| BadGlyph::new(self.glyph_name.clone(), e))?;
                builder.try_add_source(norm_loc, instance)?;
            }
        }
        context
            .anchors
            .set_unconditionally(GlyphAnchors::new(self.glyph_name.clone(), Vec::new()));
        context.glyphs.set_unconditionally(builder.build()?);
        Ok(())
    }
}

fn take_once<T>(slot: &Mutex<Option<T>>, label: &'static str) -> Result<T, Error> {
    slot.lock()
        .ok()
        .and_then(|mut guard| guard.take())
        .ok_or_else(|| Error::InvalidEntry(label, "already consumed".into()))
}

fn validate_units_per_em(units_per_em: u16, diag_path: &Path) -> IconResult<()> {
    const MIN_UPEM: u16 = 16;
    const MAX_UPEM: u16 = 16384;
    if !(MIN_UPEM..=MAX_UPEM).contains(&units_per_em) {
        return Err(IconError::InvalidConfig(format!(
            "Invalid unitsPerEm {units_per_em} in {}",
            diag_path.display()
        )));
    }
    Ok(())
}

fn resolve_sources<'a>(
    source: &'a Font,
    space: &'a FontSpace,
    axes: &Axes,
    master_order: &[usize],
    total_masters: usize,
    template_master: &'a FontMaster,
) -> Result<(Vec<ResolvedSource<'a>>, usize), Error> {
    let default_dloc = default_design_location(axes);
    let resolved: Vec<_> = space
        .sources
        .iter()
        .map(|src| {
            let pool_idx = src.pool_idx;
            if pool_idx >= total_masters {
                return Err(Error::InvalidEntry(
                    "master pool index",
                    format!("{pool_idx} >= {total_masters}"),
                ));
            }
            let (master, style_name) = master_order
                .get(pool_idx)
                .map(|&src_idx| {
                    let master = &source.masters[src_idx];
                    (master, master.name.as_str())
                })
                .unwrap_or((template_master, src.style_name.as_str()));
            let dloc = src.location.subset_axes(axes);
            let is_default = dloc == default_dloc;
            let nloc = dloc.to_normalized(axes)?;
            Ok(ResolvedSource {
                pool_idx,
                style_name,
                master,
                nloc,
                is_default,
            })
        })
        .collect::<Result<_, Error>>()?;

    let default_idx = resolved
        .iter()
        .position(|src| src.is_default)
        .ok_or(Error::NoDefaultMaster)?;
    Ok((resolved, default_idx))
}

#[cfg(test)]
mod tests {
    use super::metadata::{build_named_instances, build_stat_axes, has_effective_gasp};
    use super::*;
    use crate::space::{AxisConfig, InstanceLocation, populate_space_from_source};
    use fontdrasil::coords::{DesignCoord, DesignLocation};
    use fontir::orchestration::{Context, Flags};
    use write_fonts::types::Tag;

    fn sample_two_master_font() -> Font {
        let raw = r#"{
.formatVersion = 3;
axes = ({ name = Weight; tag = wght; });
familyName = "Test Icons";
fontMaster = (
{
axesValues = (400);
customParameters = (
{ name = typoAscender; value = 900; },
{ name = "meta Table"; value = ( { tag = dlng; data = "und-Zsym"; } ); }
);
id = "M_REG";
metricValues = ( { pos = 900; }, { pos = 700; }, { pos = -100; } );
name = Regular;
},
{
axesValues = (700);
customParameters = ({ name = typoAscender; value = 950; });
id = "M_BOLD";
metricValues = ( { pos = 950; }, { pos = 700; }, { pos = -100; } );
name = Bold;
}
);
glyphs = ({
glyphname = ".notdef";
layers = (
{ layerId = "M_REG"; width = 1000; },
{ layerId = "M_BOLD"; width = 1000; }
);
});
metrics = ({ type = ascender; }, { type = "cap height"; }, { type = descender; });
unitsPerEm = 1000;
versionMajor = 1;
versionMinor = 2;
}"#;
        Font::load_from_string(raw).unwrap()
    }

    fn build_test_source(font: &Font) -> InMemoryFontSource {
        let mut space = FontSpace::default();
        let _ = populate_space_from_source(&mut space, font).unwrap();
        let ir_axes = to_ir_axes(&space.axes).unwrap();
        let design_space = Arc::new(DesignSpace::new(font, &ir_axes, &[]).unwrap());
        let master_order: Vec<usize> = (0..font.masters.len()).collect();
        space.sources = design_space
            .masters
            .iter()
            .enumerate()
            .map(|(pool_idx, master)| crate::space::SourceLocation {
                pool_idx,
                style_name: font.masters[pool_idx].name.clone(),
                location: master.location.clone(),
            })
            .collect();
        let outlines = Outline::read(
            font,
            &font.glyphs[".notdef"],
            crate::outline::CurveMode::Fontc,
        )
        .unwrap();
        let pool = Arc::new(HashMap::from([(0, outlines)]));
        let specs = vec![InMemoryGlyphSpec {
            glyph_name: GlyphName::new(".notdef"),
            orig_glyph_idx: 0,
            export: true,
            codepoints: HashSet::from([0xE001]),
        }];
        InMemoryFontSource::try_new(FontSourceBuildArgs {
            source: font,
            diag_path: Path::new("out.ttf"),
            family_name_override: None,
            space: &space,
            design_space,
            master_order: &master_order,
            total_masters: master_order.len(),
            glyph_pool: pool,
            glyph_specs: specs,
            fea_content: String::new(),
        })
        .unwrap()
    }

    #[test]
    fn test_metadata_forwards_custom_params_and_records_all_master_metrics() {
        let font = sample_two_master_font();
        let src = build_test_source(&font);
        let (meta, _) = take_once(&src.static_metadata, "static metadata").unwrap();
        let metrics = take_once(&src.global_metrics, "global metrics").unwrap();
        assert_eq!(meta.misc.feature_generation, Some(Vec::new()));
        assert_eq!(meta.misc.gasp.len(), 1);
        assert_eq!(meta.misc.meta_table.as_ref().unwrap().dlng.len(), 1);
        assert!(meta.misc.panose.is_none());
        assert!(meta.misc.is_fixed_pitch.is_none());
        assert!(meta.misc.unicode_range_bits.is_none());
        assert!(metrics.iter().any(|(_, deltas)| deltas.len() == 2));
    }

    #[test]
    fn test_build_stat_axes_uses_axis_display_name() {
        let space = FontSpace {
            axes: vec![AxisConfig {
                tag: "wght".into(),
                name: "Weight".into(),
                min: 100.0,
                default: 400.0,
                max: 700.0,
                map: Vec::new(),
                stat: Vec::new(),
            }],
            ..FontSpace::default()
        };
        let axes = to_ir_axes(&space.axes).unwrap();
        let stat = build_stat_axes(&space, &axes);
        assert_eq!(stat.len(), 1);
        assert_eq!(stat[0].name, "Weight");
    }

    #[test]
    fn test_head_flags_ignores_out_of_range_bit_indices() {
        let mut font = sample_two_master_font();
        font.custom_parameters.head_flags = Some(vec![-1, 0, 1, 16, 100]);
        let src = build_test_source(&font);
        let (meta, _) = take_once(&src.static_metadata, "static metadata").unwrap();
        assert_eq!(meta.misc.head_flags.bits(), 0x0003);
    }

    #[test]
    fn test_build_glyph_order_preserves_source_order_and_sorts_leftovers() {
        let mk = |name: &str, idx: usize| InMemoryGlyphSpec {
            glyph_name: GlyphName::new(name),
            orig_glyph_idx: idx,
            export: true,
            codepoints: HashSet::new(),
        };
        let specs = vec![
            mk("zeta", 0),
            mk("alpha", 1),
            mk(".notdef", 2),
            mk("beta", 3),
        ];
        let order = build_glyph_order(&[".notdef", "missing", "beta", ".notdef"], &specs);
        let names: Vec<&str> = order.names().map(GlyphName::as_str).collect();
        assert_eq!(names, vec![".notdef", "beta", "alpha", "zeta"]);
    }

    #[test]
    fn test_build_named_instances_defaults_omitted_axes_and_filters_out_of_range() {
        let wght = Tag::new(b"wght");
        let space = FontSpace {
            axes: vec![AxisConfig {
                tag: "wght".into(),
                name: "Weight".into(),
                min: 100.0,
                default: 400.0,
                max: 700.0,
                map: Vec::new(),
                stat: Vec::new(),
            }],
            instances: vec![
                InstanceLocation {
                    name: "Default".into(),
                    location: DesignLocation::new(),
                },
                InstanceLocation {
                    name: "Bold".into(),
                    location: [(wght, DesignCoord::new(700.0))].into_iter().collect(),
                },
                InstanceLocation {
                    name: "TooHeavy".into(),
                    location: [(wght, DesignCoord::new(900.0))].into_iter().collect(),
                },
            ],
            ..FontSpace::default()
        };
        let axes = to_ir_axes(&space.axes).unwrap();
        let instances = build_named_instances(&space, &axes);
        let names: Vec<&str> = instances.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, vec!["Default", "Bold"]);
        assert_eq!(instances[0].location.get(wght).unwrap().to_f64(), 400.0);
    }

    #[test]
    fn test_glyph_work_populates_context_and_moves_codepoints() {
        let font = sample_two_master_font();
        let src = build_test_source(&font);
        let works = src.create_glyph_ir_work().unwrap();
        assert_eq!(works.len(), 1);
        let work = &works[0];
        let root = Context::new_root(Flags::default());
        let ctx = root.copy_for_work(work.read_access(), work.write_access());
        work.exec(&ctx).unwrap();

        let glyph = root.get_glyph(".notdef");
        assert_eq!(glyph.codepoints, HashSet::from([0xE001]));
        assert_eq!(glyph.sources().len(), 2);
        assert!(root.get_anchor(".notdef").anchors.is_empty());
        assert!(work.exec(&ctx).is_err());
    }

    #[test]
    fn test_gasp_ranges_and_has_effective_gasp() {
        use std::collections::BTreeMap;

        let mut font = sample_two_master_font();
        assert!(!has_effective_gasp(&font));

        font.custom_parameters.gasp_table = Some(BTreeMap::new());
        assert!(!has_effective_gasp(&font));

        // Out-of-range behavior values are skipped; if none remain, falls back to default.
        font.custom_parameters.gasp_table = Some(BTreeMap::from([(65535, -1), (10, 70_000)]));
        assert!(!has_effective_gasp(&font));
        let src = build_test_source(&font);
        let (meta, _) = take_once(&src.static_metadata, "static metadata").unwrap();
        assert_eq!(meta.misc.gasp.len(), 1);
        assert_eq!(meta.misc.gasp[0].range_gasp_behavior.bits(), 0x000F);

        // Valid OpenType 0x0000 behavior is preserved and counts as an effective gasp table.
        font.custom_parameters.gasp_table = Some(BTreeMap::from([(65535, 0)]));
        assert!(has_effective_gasp(&font));
        let src = build_test_source(&font);
        let (meta, _) = take_once(&src.static_metadata, "static metadata").unwrap();
        assert_eq!(meta.misc.gasp.len(), 1);
        assert_eq!(meta.misc.gasp[0].range_gasp_behavior.bits(), 0x0000);
    }

    #[test]
    fn test_build_global_metrics_skips_synthesized_masters() {
        use crate::space::SourceLocation;
        use fontir::ir::GlobalMetric;

        let font = sample_two_master_font();
        let mut space = FontSpace::default();
        let master_order = populate_space_from_source(&mut space, &font).unwrap();
        assert_eq!(master_order.len(), 2);

        // Append a synthesized intermediate master at wght=550 (pool_idx >= master_order.len()).
        space.sources.push(SourceLocation {
            pool_idx: 2,
            style_name: "Synth_0".into(),
            location: [(Tag::new(b"wght"), DesignCoord::new(550.0))]
                .into_iter()
                .collect(),
        });
        let ir_axes = to_ir_axes(&space.axes).unwrap();
        let mapping = crate::space::SpaceMapping {
            name: "Synth_0".into(),
            input: [(Tag::new(b"wght"), DesignCoord::new(550.0))]
                .into_iter()
                .collect(),
            output: [(Tag::new(b"wght"), DesignCoord::new(550.0))]
                .into_iter()
                .collect(),
        };
        let design_space = Arc::new(DesignSpace::new(&font, &ir_axes, &[mapping]).unwrap());
        let master_order: Vec<usize> = (0..font.masters.len()).collect();
        space.sources = design_space
            .masters
            .iter()
            .enumerate()
            .map(|(pool_idx, master)| SourceLocation {
                pool_idx,
                style_name: font
                    .masters
                    .get(pool_idx)
                    .map(|m| m.name.clone())
                    .unwrap_or_else(|| "Synth_0".into()),
                location: master.location.clone(),
            })
            .collect();
        let outlines = Outline::read(
            &font,
            &font.glyphs[".notdef"],
            crate::outline::CurveMode::Fontc,
        )
        .unwrap();
        let pool = Arc::new(HashMap::from([(0, outlines)]));
        let specs = vec![InMemoryGlyphSpec {
            glyph_name: GlyphName::new(".notdef"),
            orig_glyph_idx: 0,
            export: true,
            codepoints: HashSet::new(),
        }];
        let src = InMemoryFontSource::try_new(FontSourceBuildArgs {
            source: &font,
            diag_path: Path::new("out.ttf"),
            family_name_override: None,
            space: &space,
            design_space,
            master_order: &master_order,
            total_masters: 3,
            glyph_pool: pool,
            glyph_specs: specs,
            fea_content: String::new(),
        })
        .unwrap();
        let metrics = take_once(&src.global_metrics, "global metrics").unwrap();
        let (_, typo_asc) = metrics
            .iter()
            .find(|(m, _)| matches!(m, GlobalMetric::Os2TypoAscender))
            .expect("Os2TypoAscender present");
        assert_eq!(typo_asc.len(), 2, "synthesized master must not be recorded");
    }
}
