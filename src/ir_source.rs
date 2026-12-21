//! Zero-disk `fontir::source::Source` backed by pre-lowered in-memory master outlines.

pub(crate) mod metadata;

use crate::error::{Error as IconError, Result as IconResult};
use crate::space::{FontSpace, is_on_point_axes, to_ir_axes};
use crate::synth::{locations_equal, origin_normalized_location};
use fontdrasil::coords::NormalizedLocation;
use fontdrasil::orchestration::{Access, AccessBuilder, Work};
use fontdrasil::types::{Axes, GlyphName};
use fontir::error::Error;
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
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// Shared pre-lowered glyph outlines indexed by `[orig_glyph_idx][pool_master_idx]`.
pub(crate) type MasterGlyphPool = Vec<Vec<Option<ir::GlyphInstance>>>;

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
    glyph_pool: Arc<MasterGlyphPool>,
    master_norm_locs: Arc<[(usize, NormalizedLocation)]>,
    uses_default_gasp: bool,
}

pub(super) struct ResolvedSource<'a> {
    pub(super) pool_idx: usize,
    pub(super) style_name: &'a str,
    pub(super) master: &'a FontMaster,
    pub(super) nloc: NormalizedLocation,
}

/// Inputs used to construct an [`InMemoryFontSource`].
pub(crate) struct FontSourceBuildArgs<'a> {
    pub source: &'a Font,
    pub diag_path: &'a Path,
    pub family_name_override: Option<&'a str>,
    pub space: &'a FontSpace,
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
            .ok_or_else(|| IconError::Parse("Source has zero masters".into()))?;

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

        let (static_metadata, uses_default_gasp) = build_static_metadata(
            source,
            family_name_override,
            space,
            axes,
            &resolved,
            &resolved[default_idx],
        )
        .map_err(wrap_ir)?;
        let global_metrics = build_global_metrics(
            source,
            &resolved,
            master_order.len(),
            default_idx,
            &static_metadata.axes,
        )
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
            glyph_pool,
            master_norm_locs,
            uses_default_gasp,
        })
    }

    pub(crate) fn uses_default_gasp(&self) -> bool {
        self.uses_default_gasp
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
        let pool_masters = &self.glyph_pool[self.orig_glyph_idx];
        for (pool_idx, norm_loc) in self.master_norm_locs.iter() {
            if let Some(instance) = pool_masters.get(*pool_idx).and_then(Option::as_ref) {
                builder.try_add_source(norm_loc, instance.clone())?;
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
    let origin_nloc = origin_normalized_location(axes);
    let num_authored = master_order.len();
    let point_axes: Vec<_> = axes
        .iter()
        .filter(|axis| axis.is_point())
        .map(|axis| (axis.tag, axis.default.to_design(&axis.converter).to_f64()))
        .collect();
    let mut resolved = Vec::with_capacity(space.sources.len());
    let mut exact_default_idx = None;
    let mut near_default_idx = None;

    for src in &space.sources {
        let pool_idx = src.pool_idx;
        if pool_idx >= total_masters {
            return Err(Error::InvalidEntry(
                "master pool index",
                format!("{pool_idx} >= {total_masters}"),
            ));
        }
        // Drop masters off any point axis's fixed coordinate before `StaticMetadata::new`
        // strips point axes and would otherwise emit `DeltaError::DuplicateLocation`.
        if !is_on_point_axes(&src.location, &point_axes) {
            continue;
        }
        let (master, style_name) = master_order
            .get(pool_idx)
            .map(|&src_idx| {
                let master = &source.masters[src_idx];
                (master, master.name.as_str())
            })
            .unwrap_or((template_master, src.style_name.as_str()));
        let dloc = src.location.subset_axes(axes);
        let is_near_default = locations_equal(&dloc, &default_dloc);
        // Snap every master within `LOCATION_EPSILON` of default to exact origin so downstream
        // `fontir`/`fontbe` recognize the default region and duplicate near-default masters
        // collapse cleanly (failing with `DuplicateLocation` instead of emitting a near-zero
        // region).
        let nloc = if is_near_default {
            origin_nloc.clone()
        } else {
            dloc.to_normalized(axes)?
        };
        if pool_idx < num_authored {
            if exact_default_idx.is_none() && dloc == default_dloc {
                exact_default_idx = Some(resolved.len());
            } else if near_default_idx.is_none() && is_near_default {
                near_default_idx = Some(resolved.len());
            }
        }
        resolved.push(ResolvedSource {
            pool_idx,
            style_name,
            master,
            nloc,
        });
    }

    let default_idx = exact_default_idx
        .or(near_default_idx)
        .ok_or(Error::NoDefaultMaster)?;
    Ok((resolved, default_idx))
}

#[cfg(test)]
mod tests {
    use super::metadata::{build_named_instances, build_stat_axes};
    use super::*;
    use crate::space::{AxisConfig, InstanceLocation, populate_space_from_source};
    use fontdrasil::coords::{DesignCoord, DesignLocation, NormalizedCoord};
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
        let master_order = populate_space_from_source(&mut space, font).unwrap();
        let pool = Arc::new(vec![vec![
            Some(ir::GlyphInstance::default());
            master_order.len()
        ]]);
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
    fn test_head_flags_forwards_valid_bit_indices() {
        let mut font = sample_two_master_font();
        font.custom_parameters.head_flags = Some(vec![0, 1]);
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
    fn test_gasp_ranges_and_uses_default_gasp() {
        use std::collections::BTreeMap;

        let mut font = sample_two_master_font();
        let src = build_test_source(&font);
        assert!(src.uses_default_gasp());

        font.custom_parameters.gasp_table = Some(BTreeMap::new());
        let src = build_test_source(&font);
        assert!(src.uses_default_gasp());

        // Out-of-range PPEM entries are ignored by glyphs2fontir; if none remain, falls back.
        font.custom_parameters.gasp_table = Some(BTreeMap::from([(-1, 0x000F), (70_000, 0x000F)]));
        let src = build_test_source(&font);
        assert!(src.uses_default_gasp());
        let (meta, _) = take_once(&src.static_metadata, "static metadata").unwrap();
        assert_eq!(meta.misc.gasp.len(), 1);
        assert_eq!(meta.misc.gasp[0].range_gasp_behavior.bits(), 0x000F);

        // Valid explicit gasp entries suppress the default non-hinting gasp/prep fallback.
        font.custom_parameters.gasp_table = Some(BTreeMap::from([(8, 0x0002), (65535, 0x000F)]));
        let src = build_test_source(&font);
        assert!(!src.uses_default_gasp());
        let (meta, _) = take_once(&src.static_metadata, "static metadata").unwrap();
        assert_eq!(meta.misc.gasp.len(), 2);
        assert_eq!(meta.misc.gasp[0].range_max_ppem, 8);
        assert_eq!(meta.misc.gasp[0].range_gasp_behavior.bits(), 0x0002);
        assert_eq!(meta.misc.gasp[1].range_max_ppem, 65535);
        assert_eq!(meta.misc.gasp[1].range_gasp_behavior.bits(), 0x000F);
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
        let pool = Arc::new(vec![vec![Some(ir::GlyphInstance::default()); 3]]);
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

    #[test]
    fn test_requires_authored_default_master_and_guards_global_metrics() {
        use crate::space::SourceLocation;

        let font = sample_two_master_font();
        let wght = Tag::new(b"wght");
        let mut space = FontSpace {
            axes: vec![AxisConfig {
                tag: "wght".into(),
                name: "Weight".into(),
                min: 400.0,
                default: 550.0,
                max: 700.0,
                map: Vec::new(),
                stat: Vec::new(),
            }],
            ..FontSpace::default()
        };
        let master_order = populate_space_from_source(&mut space, &font).unwrap();
        // Only a synthesized master sits at default wght=550; must fail with NoDefaultMaster.
        space.sources.push(SourceLocation {
            pool_idx: master_order.len(),
            style_name: "Synth_0".into(),
            location: [(wght, DesignCoord::new(550.0))].into_iter().collect(),
        });
        let pool = Arc::new(vec![vec![Some(ir::GlyphInstance::default()); 3]]);
        let mk_specs = || {
            vec![InMemoryGlyphSpec {
                glyph_name: GlyphName::new(".notdef"),
                orig_glyph_idx: 0,
                export: true,
                codepoints: HashSet::new(),
            }]
        };
        let res = InMemoryFontSource::try_new(FontSourceBuildArgs {
            source: &font,
            diag_path: Path::new("out.ttf"),
            family_name_override: None,
            space: &space,
            master_order: &master_order,
            total_masters: 3,
            glyph_pool: Arc::clone(&pool),
            glyph_specs: mk_specs(),
            fea_content: String::new(),
        });
        assert!(matches!(res, Err(IconError::Fontc(msg)) if msg.contains("No default master")));

        // Zero surviving authored masters (only synthesized default) also returns NoDefaultMaster.
        let synth_only = FontSpace {
            axes: space.axes.clone(),
            sources: vec![space.sources.last().unwrap().clone()],
            ..FontSpace::default()
        };
        let res = InMemoryFontSource::try_new(FontSourceBuildArgs {
            source: &font,
            diag_path: Path::new("out.ttf"),
            family_name_override: None,
            space: &synth_only,
            master_order: &master_order,
            total_masters: 3,
            glyph_pool: pool,
            glyph_specs: mk_specs(),
            fea_content: String::new(),
        });
        assert!(matches!(res, Err(IconError::Fontc(msg)) if msg.contains("No default master")));

        // Direct `build_global_metrics` guard against empty or missing authored default.
        let axes = to_ir_axes(&space.axes).unwrap();
        assert!(matches!(
            build_global_metrics(&font, &[], 0, 0, &axes),
            Err(Error::NoDefaultMaster)
        ));
        let non_default_only = [ResolvedSource {
            pool_idx: 0,
            style_name: "Bold",
            master: &font.masters[1],
            nloc: [(wght, NormalizedCoord::new(1.0))].into_iter().collect(),
        }];
        assert!(matches!(
            build_global_metrics(&font, &non_default_only, 2, 0, &axes),
            Err(Error::NoDefaultMaster)
        ));
    }

    #[test]
    fn test_point_axis_filters_off_default_masters_and_handles_mapped_point_axis() {
        use fontir::ir::GlobalMetric;

        let font = Font::load_from_string(
            r#"{
.formatVersion = 3;
axes = ({ name = Fill; tag = FILL; }, { name = Weight; tag = wght; });
familyName = "Point Axis Icons";
fontMaster = (
  { axesValues = (0, 400); customParameters = ({ name = typoAscender; value = 900; }); id = "M0"; name = Regular; },
  { axesValues = (0, 700); customParameters = ({ name = typoAscender; value = 950; }); id = "M1"; name = Bold; },
  { axesValues = (100, 400); customParameters = ({ name = typoAscender; value = 800; }); id = "M2"; name = "Regular Filled"; },
  { axesValues = (100, 700); customParameters = ({ name = typoAscender; value = 850; }); id = "M3"; name = "Bold Filled"; }
);
glyphs = ({
  glyphname = ".notdef";
  layers = (
    { layerId = "M0"; width = 1000; },
    { layerId = "M1"; width = 1000; },
    { layerId = "M2"; width = 1000; },
    { layerId = "M3"; width = 1000; }
  );
});
unitsPerEm = 1000;
versionMajor = 1;
versionMinor = 0;
}"#,
        )
        .unwrap();
        let mut space = FontSpace {
            axes: vec![
                AxisConfig {
                    tag: "FILL".into(),
                    name: "Fill".into(),
                    min: 0.0,
                    default: 0.0,
                    max: 0.0,
                    map: Vec::new(),
                    stat: Vec::new(),
                },
                AxisConfig {
                    tag: "wght".into(),
                    name: "Weight".into(),
                    min: 400.0,
                    default: 400.0,
                    max: 700.0,
                    map: Vec::new(),
                    stat: Vec::new(),
                },
            ],
            ..FontSpace::default()
        };
        let master_order = populate_space_from_source(&mut space, &font).unwrap();
        let pool = Arc::new(vec![vec![Some(ir::GlyphInstance::default()); 4]]);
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
            master_order: &master_order,
            total_masters: 4,
            glyph_pool: pool,
            glyph_specs: specs,
            fea_content: String::new(),
        })
        .unwrap();
        assert_eq!(src.master_norm_locs.len(), 2);
        let (meta, _) = take_once(&src.static_metadata, "static metadata").unwrap();
        assert_eq!(meta.axes.len(), 1);
        let metrics = take_once(&src.global_metrics, "global metrics").unwrap();
        let (_, typo_asc) = metrics
            .iter()
            .find(|(m, _)| matches!(m, GlobalMetric::Os2TypoAscender))
            .unwrap();
        assert_eq!(typo_asc.len(), 2);

        // Mapped point axis matches against its mapped design coordinate (100).
        space.axes[0].map = vec![[0.0, 100.0]];
        let pool = Arc::new(vec![vec![Some(ir::GlyphInstance::default()); 4]]);
        let specs = vec![InMemoryGlyphSpec {
            glyph_name: GlyphName::new(".notdef"),
            orig_glyph_idx: 0,
            export: true,
            codepoints: HashSet::new(),
        }];
        let mapped_src = InMemoryFontSource::try_new(FontSourceBuildArgs {
            source: &font,
            diag_path: Path::new("out.ttf"),
            family_name_override: None,
            space: &space,
            master_order: &master_order,
            total_masters: 4,
            glyph_pool: pool,
            glyph_specs: specs,
            fea_content: String::new(),
        })
        .unwrap();
        assert_eq!(mapped_src.master_norm_locs.len(), 2);
    }

    #[test]
    fn test_default_master_matches_within_location_epsilon() {
        let font = sample_two_master_font();
        let wght = Tag::new(b"wght");
        let mut space = FontSpace::default();
        let master_order = populate_space_from_source(&mut space, &font).unwrap();
        let reg_pos = space
            .sources
            .iter()
            .position(|s| s.style_name == "Regular")
            .unwrap();
        let pool = Arc::new(vec![vec![Some(ir::GlyphInstance::default()); 2]]);
        let mk_specs = || {
            vec![InMemoryGlyphSpec {
                glyph_name: GlyphName::new(".notdef"),
                orig_glyph_idx: 0,
                export: true,
                codepoints: HashSet::new(),
            }]
        };

        // Within 1e-9 matches default and snaps normalized location to exact 0.0.
        space.sources[reg_pos]
            .location
            .insert(wght, DesignCoord::new(400.0 + 5e-10));
        let src = InMemoryFontSource::try_new(FontSourceBuildArgs {
            source: &font,
            diag_path: Path::new("out.ttf"),
            family_name_override: None,
            space: &space,
            master_order: &master_order,
            total_masters: 2,
            glyph_pool: Arc::clone(&pool),
            glyph_specs: mk_specs(),
            fea_content: String::new(),
        })
        .unwrap();
        assert!(src.master_norm_locs.iter().any(|(_, loc)| loc.is_default()));

        // Beyond 1e-9 is rejected with NoDefaultMaster.
        space.sources[reg_pos]
            .location
            .insert(wght, DesignCoord::new(400.0 + 1e-6));
        let res = InMemoryFontSource::try_new(FontSourceBuildArgs {
            source: &font,
            diag_path: Path::new("out.ttf"),
            family_name_override: None,
            space: &space,
            master_order: &master_order,
            total_masters: 2,
            glyph_pool: pool,
            glyph_specs: mk_specs(),
            fea_content: String::new(),
        });
        assert!(matches!(res, Err(IconError::Fontc(msg)) if msg.contains("No default master")));
    }

    #[test]
    fn test_snaps_all_near_default_masters_and_prefers_exact_default() {
        use crate::space::SourceLocation;

        let font = Font::load_from_string(
            r#"{
.formatVersion = 3;
axes = ({ name = Weight; tag = wght; });
familyName = "Dup Default";
fontMaster = (
  { axesValues = (400); id = "M0"; name = Alpha; },
  { axesValues = (400); id = "M1"; name = Beta; },
  { axesValues = (700); id = "M2"; name = Bold; }
);
glyphs = ({
  glyphname = ".notdef";
  layers = (
    { layerId = "M0"; width = 1000; },
    { layerId = "M1"; width = 1000; },
    { layerId = "M2"; width = 1000; }
  );
});
unitsPerEm = 1000;
versionMajor = 1;
versionMinor = 0;
}"#,
        )
        .unwrap();
        let wght = Tag::new(b"wght");
        let wght_axis = || AxisConfig {
            tag: "wght".into(),
            name: "Weight".into(),
            min: 100.0,
            default: 400.0,
            max: 700.0,
            map: Vec::new(),
            stat: Vec::new(),
        };

        for (label, alpha_w, beta_w, expected_default) in [
            ("identical_near", 400.0 + 5e-10, 400.0 + 5e-10, "Alpha"),
            ("distinct_near", 400.0 + 2e-10, 400.0 + 8e-10, "Alpha"),
            ("near_then_exact", 400.0 + 2e-10, 400.0, "Beta"),
            ("exact_then_near", 400.0, 400.0 + 5e-10, "Alpha"),
        ] {
            let mut space = FontSpace {
                axes: vec![wght_axis()],
                ..FontSpace::default()
            };
            let master_order = populate_space_from_source(&mut space, &font).unwrap();
            assert_eq!(space.sources[0].style_name, "Alpha");
            assert_eq!(space.sources[1].style_name, "Beta");
            space.sources[0]
                .location
                .insert(wght, DesignCoord::new(alpha_w));
            space.sources[1]
                .location
                .insert(wght, DesignCoord::new(beta_w));

            let axes = to_ir_axes(&space.axes).unwrap();
            let (resolved, default_idx) = resolve_sources(
                &font,
                &space,
                &axes,
                &master_order,
                master_order.len(),
                &font.masters[master_order[0]],
            )
            .unwrap();
            assert_eq!(
                resolved[default_idx].style_name, expected_default,
                "{label}"
            );
            assert!(resolved[0].nloc.is_default(), "{label}: Alpha not snapped");
            assert!(resolved[1].nloc.is_default(), "{label}: Beta not snapped");
            assert_eq!(resolved[0].nloc, resolved[1].nloc, "{label}");
            assert!(!resolved[2].nloc.is_default(), "{label}: Bold snapped");

            let pool = Arc::new(vec![vec![Some(ir::GlyphInstance::default()); 3]]);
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
                master_order: &master_order,
                total_masters: 3,
                glyph_pool: pool,
                glyph_specs: specs,
                fea_content: String::new(),
            })
            .unwrap();
            let works = src.create_glyph_ir_work().unwrap();
            let work = &works[0];
            let root = Context::new_root(Flags::default());
            let ctx = root.copy_for_work(work.read_access(), work.write_access());
            let err = work.exec(&ctx).expect_err(label);
            assert!(
                matches!(err, Error::BadGlyph(_)) && err.to_string().contains("duplicate location"),
                "{label}: expected DuplicateLocation, got {err}"
            );
        }

        // A synthesized near-default master also snaps to origin without qualifying as authored.
        let mut synth_space = FontSpace {
            axes: vec![wght_axis()],
            ..FontSpace::default()
        };
        let master_order = populate_space_from_source(&mut synth_space, &font).unwrap();
        synth_space.sources.remove(1);
        synth_space.sources.push(SourceLocation {
            pool_idx: master_order.len(),
            style_name: "SynthNear".into(),
            location: [(wght, DesignCoord::new(400.0 + 5e-10))]
                .into_iter()
                .collect(),
        });
        let axes = to_ir_axes(&synth_space.axes).unwrap();
        let (resolved, default_idx) = resolve_sources(
            &font,
            &synth_space,
            &axes,
            &master_order,
            master_order.len() + 1,
            &font.masters[master_order[0]],
        )
        .unwrap();
        assert_eq!(resolved[default_idx].style_name, "Alpha");
        assert!(resolved[2].nloc.is_default());
        synth_space.sources.remove(0);
        assert!(matches!(
            resolve_sources(
                &font,
                &synth_space,
                &axes,
                &master_order,
                master_order.len() + 1,
                &font.masters[master_order[0]],
            ),
            Err(Error::NoDefaultMaster)
        ));
    }

    #[test]
    fn test_build_named_instances_drops_folded_out_of_range_reversed_map() {
        let slnt = Tag::new(b"slnt");
        let mk = |name: &str, design: f64| InstanceLocation {
            name: name.into(),
            location: [(slnt, DesignCoord::new(design))].into_iter().collect(),
        };
        let space = FontSpace {
            axes: vec![AxisConfig {
                tag: "slnt".into(),
                name: "Slant".into(),
                min: -12.0,
                default: 0.0,
                max: 0.0,
                map: vec![[-12.0, 12.0], [0.0, 0.0]],
                stat: Vec::new(),
            }],
            instances: vec![
                mk("FoldedBelow", -6.0),
                mk("Upright", 0.0),
                mk("HalfSlant", 6.0),
                mk("FullSlant", 12.0),
                mk("FoldedAbove", 18.0),
                mk("FoldedMax", 24.0),
            ],
            ..FontSpace::default()
        };
        let axes = to_ir_axes(&space.axes).unwrap();
        let instances = build_named_instances(&space, &axes);
        let got: Vec<(&str, f64)> = instances
            .iter()
            .map(|i| (i.name.as_str(), i.location.get(slnt).unwrap().to_f64()))
            .collect();
        assert_eq!(
            got,
            vec![("Upright", 0.0), ("HalfSlant", -6.0), ("FullSlant", -12.0)]
        );
    }

    #[test]
    fn test_build_global_metrics_isolates_chosen_default_from_snapped_duplicate() {
        use fontir::ir::GlobalMetric;

        let font = Font::load_from_string(
            r#"{
.formatVersion = 3;
axes = ({ name = Weight; tag = wght; });
familyName = "Dup Default Metrics";
fontMaster = (
  {
    axesValues = (400);
    customParameters = (
      { name = typoAscender; value = 880; },
      { name = hheaAscender; value = 910; }
    );
    id = "M0";
    metricValues = ( { pos = 880; }, { pos = 700; }, { pos = -120; } );
    name = Alpha;
  },
  {
    axesValues = (400);
    customParameters = (
      { name = typoAscender; value = 600; },
      { name = winAscent; value = 1500; },
      { name = underlinePosition; value = -250; }
    );
    id = "M1";
    metricValues = ( { pos = 600; }, { pos = 500; }, { pos = -300; } );
    name = Beta;
  },
  {
    axesValues = (700);
    customParameters = ({ name = typoAscender; value = 920; });
    id = "M2";
    metricValues = ( { pos = 920; }, { pos = 720; }, { pos = -100; } );
    name = Bold;
  }
);
glyphs = (
  {
    glyphname = ".notdef";
    layers = (
      { layerId = "M0"; width = 1000; },
      { layerId = "M2"; width = 1000; }
    );
  },
  {
    glyphname = "beta_only";
    layers = (
      { layerId = "M1"; width = 1000; },
      { layerId = "M2"; width = 1000; }
    );
  }
);
metrics = ({ type = ascender; }, { type = "cap height"; }, { type = descender; });
unitsPerEm = 1000;
versionMajor = 1;
versionMinor = 0;
}"#,
        )
        .unwrap();
        let wght = Tag::new(b"wght");
        let bold: NormalizedLocation = [(wght, NormalizedCoord::new(1.0))].into_iter().collect();

        for (label, swap_order) in [("alpha_then_beta", false), ("beta_then_alpha", true)] {
            let mut space = FontSpace {
                axes: vec![AxisConfig {
                    tag: "wght".into(),
                    name: "Weight".into(),
                    min: 400.0,
                    default: 400.0,
                    max: 700.0,
                    map: Vec::new(),
                    stat: Vec::new(),
                }],
                ..FontSpace::default()
            };
            let master_order = populate_space_from_source(&mut space, &font).unwrap();
            let alpha_pos = space
                .sources
                .iter()
                .position(|s| s.style_name == "Alpha")
                .unwrap();
            let beta_pos = space
                .sources
                .iter()
                .position(|s| s.style_name == "Beta")
                .unwrap();
            let alpha_pool = space.sources[alpha_pos].pool_idx;
            let beta_pool = space.sources[beta_pos].pool_idx;
            let bold_pool = space
                .sources
                .iter()
                .find(|s| s.style_name == "Bold")
                .unwrap()
                .pool_idx;
            space.sources[alpha_pos]
                .location
                .insert(wght, DesignCoord::new(400.0));
            space.sources[beta_pos]
                .location
                .insert(wght, DesignCoord::new(400.0 + 5e-10));
            if swap_order {
                space.sources.swap(alpha_pos, beta_pos);
            }

            let mut notdef_layers = vec![None; master_order.len()];
            notdef_layers[alpha_pool] = Some(ir::GlyphInstance::default());
            notdef_layers[bold_pool] = Some(ir::GlyphInstance::default());
            let mut beta_layers = vec![None; master_order.len()];
            beta_layers[beta_pool] = Some(ir::GlyphInstance::default());
            beta_layers[bold_pool] = Some(ir::GlyphInstance::default());
            let pool = Arc::new(vec![notdef_layers, beta_layers]);
            let specs = vec![
                InMemoryGlyphSpec {
                    glyph_name: GlyphName::new(".notdef"),
                    orig_glyph_idx: 0,
                    export: true,
                    codepoints: HashSet::new(),
                },
                InMemoryGlyphSpec {
                    glyph_name: GlyphName::new("beta_only"),
                    orig_glyph_idx: 1,
                    export: true,
                    codepoints: HashSet::new(),
                },
            ];
            let src = InMemoryFontSource::try_new(FontSourceBuildArgs {
                source: &font,
                diag_path: Path::new("out.ttf"),
                family_name_override: None,
                space: &space,
                master_order: &master_order,
                total_masters: master_order.len(),
                glyph_pool: pool,
                glyph_specs: specs,
                fea_content: String::new(),
            })
            .unwrap();
            let (meta, _) = take_once(&src.static_metadata, "static metadata").unwrap();
            let metrics = take_once(&src.global_metrics, "global metrics").unwrap();
            let origin = origin_normalized_location(&meta.axes);

            assert_eq!(
                metrics.get(GlobalMetric::Ascender, &origin).into_inner(),
                880.0,
                "{label}"
            );
            assert_eq!(
                metrics.get(GlobalMetric::CapHeight, &origin).into_inner(),
                700.0,
                "{label}"
            );
            assert_eq!(
                metrics.get(GlobalMetric::Descender, &origin).into_inner(),
                -120.0,
                "{label}"
            );
            assert_eq!(
                metrics
                    .get(GlobalMetric::Os2TypoAscender, &origin)
                    .into_inner(),
                880.0,
                "{label}"
            );
            assert_eq!(
                metrics
                    .get(GlobalMetric::HheaAscender, &origin)
                    .into_inner(),
                910.0,
                "{label}"
            );
            assert_eq!(
                metrics
                    .get(GlobalMetric::Os2WinAscent, &origin)
                    .into_inner(),
                1080.0,
                "{label}"
            );
            assert_eq!(
                metrics
                    .get(GlobalMetric::UnderlinePosition, &origin)
                    .into_inner(),
                -100.0,
                "{label}"
            );
            assert_eq!(
                metrics
                    .get(GlobalMetric::Os2TypoAscender, &bold)
                    .into_inner(),
                920.0,
                "{label}"
            );
            assert_eq!(
                metrics.deltas(GlobalMetric::Os2TypoAscender).len(),
                2,
                "{label}"
            );
        }
    }
}
