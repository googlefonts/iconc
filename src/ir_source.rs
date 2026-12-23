//! Presents a target to `fontc` as a font source.

use crate::masters::{DesignSpace, design_location, normalize};
use crate::outline::Outline;
use crate::space::{FontSpace, to_ir_axes, to_ir_variations};
use fontdrasil::coords::{NormalizedLocation, UserCoord};
use fontdrasil::orchestration::Work;
use fontdrasil::types::{Axes, GlyphName, Tag};
use fontir::error::{BadGlyph, Error};
use fontir::ir::{
    AxisValueLabel, FeatureSources, FeaturesSource, GlobalMetric, GlobalMetrics,
    GlobalMetricsBuilder, GlyphAnchors, GlyphBuilder, GlyphOrder, KerningLocations, NameKey,
    NamedInstance, PreliminaryGdefCategories, StatAxis, StaticMetadata,
};
use fontir::orchestration::{Context, IrWork, WorkId};
use fontir::source::Source;
use glyphs_reader::{Font, InstanceType};
use glyphs2fontir::source::{
    names, populate_master_global_metrics, populate_misc_metadata, selection_flags,
};
use indexmap::IndexMap;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Arc;
use write_fonts::tables::gasp::{GaspRange, GaspRangeBehavior};
use write_fonts::tables::os2::SelectionFlags;
use write_fonts::types::NameId;

/// Lightweight per-variant glyph descriptor referencing an entry in [`SharedSource::outlines`].
#[derive(Clone, Debug)]
pub(crate) struct InMemoryGlyphSpec {
    pub glyph_name: GlyphName,
    pub orig_glyph_idx: usize,
    pub export: bool,
    pub codepoints: HashSet<u32>,
}

/// The glyphs of a target by name, in source order.
pub(crate) type TargetGlyphs = IndexMap<GlyphName, TargetGlyph>;

#[derive(Debug)]
pub(crate) struct TargetGlyph {
    /// Index of the drawing in the glyph order of the source.
    pub source: usize,
    pub codepoints: Vec<u32>,
}

/// What the targets of a manifest share.
#[derive(Debug)]
pub(crate) struct SharedSource {
    /// The source without its glyphs.
    pub font: Font,
    pub space: DesignSpace,
    /// Drawings by index in the glyph order of the source, for each of its masters.
    pub outlines: HashMap<usize, Vec<Option<Outline>>>,
}

/// One target, as a source for `fontc`.
#[derive(Debug)]
pub(crate) struct IconSource(Arc<IconFont>);

#[derive(Debug)]
struct IconFont {
    shared: Arc<SharedSource>,
    glyphs: TargetGlyphs,
    metadata: StaticMetadata,
    features: FeatureSources,
    /// Location and index of the masters that are on the axes of the target.
    masters: Vec<(NormalizedLocation, usize)>,
    is_unhinted: bool,
}

impl IconSource {
    pub(crate) fn new(
        shared: Arc<SharedSource>,
        target_space: &FontSpace,
        family_name: Option<&str>,
        glyphs: TargetGlyphs,
        ligatures: String,
    ) -> Result<Self, Error> {
        let SharedSource { font, space, .. } = shared.as_ref();
        let axes = to_ir_axes(&target_space.axes)?;
        let variations = to_ir_variations(&target_space.rules, &axes)?;
        let masters: Vec<_> = (space.masters.iter().enumerate())
            .filter(|(_, master)| space.is_on(&axes, &master.location))
            .map(|(i, master)| (normalize(&axes, &master.location), i))
            .collect();

        let master = font.default_master().ok_or(Error::NoDefaultMaster)?;
        let flags = selection_flags(font, master, None);
        let mut metadata = StaticMetadata::new(
            font.units_per_em,
            font_names(font, family_name, flags),
            axes.clone().into_inner(),
            named_instances(font, space, &axes),
            masters
                .iter()
                .map(|(location, _)| location.clone())
                .collect(),
            None,
            master.italic_angle().map_or(0.0, |angle| -angle),
            None,
            false,
        )?;
        let stat = stat_axes(target_space, &metadata.axes);
        let elided_fallback = target_space
            .elided_fallback_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if stat.iter().any(|axis| !axis.labels.is_empty()) || elided_fallback.is_some() {
            metadata.set_stat(stat, elided_fallback)?;
        }
        metadata.variations = variations;
        populate_misc_metadata(&mut metadata.misc, font, master, None, flags)?;
        // `iconc` generates its own ligature FEA; keep source `userData` from enabling `fontc`'s
        // automatic feature writers.
        metadata.misc.feature_generation = Some(Vec::new());
        let is_unhinted = metadata.misc.gasp.is_empty();
        if is_unhinted {
            metadata.misc.gasp.push(GaspRange {
                range_max_ppem: u16::MAX,
                range_gasp_behavior: GaspRangeBehavior::all(),
            });
        }

        let features = FeaturesSource::from_string(ligatures);
        Ok(Self(Arc::new(IconFont {
            shared,
            glyphs,
            metadata,
            features: FeatureSources::single(features),
            masters,
            is_unhinted,
        })))
    }

    /// Whether the source leaves it to us to set up rendering without hints.
    pub(crate) fn is_unhinted(&self) -> bool {
        self.0.is_unhinted
    }

    /// Makes work that reads this target.
    fn work(
        &self,
        id: WorkId,
        also_completes: Vec<WorkId>,
        run: impl Fn(&IconFont, &Context) -> Result<(), Error> + Send + 'static,
    ) -> Box<IrWork> {
        let icons = Arc::clone(&self.0);
        Box::new(FnWork {
            id,
            also_completes,
            run: move |context: &Context| run(&icons, context),
        })
    }
}

impl IconFont {
    fn glyph_order(&self) -> GlyphOrder {
        // A renamed glyph takes the place of the one it replaces. New names go to the end.
        let in_source = (self.shared.font.glyph_order.iter())
            .map(GlyphName::from)
            .filter(|name| self.glyphs.contains_key(name));
        let mut all: Vec<GlyphName> = self.glyphs.keys().cloned().collect();
        all.sort();
        in_source.chain(all).collect()
    }

    fn global_metrics(&self) -> Result<GlobalMetrics, Error> {
        let font = &self.shared.font;
        let mut metrics = GlobalMetricsBuilder::new();
        for (location, master) in &self.masters {
            // Derived masters come after the ones of the source, and have no metrics.
            if let Some(master) = font.masters.get(*master) {
                populate_master_global_metrics(&mut metrics, location, font, master, None);
                // There is no `vhea` table, so `MVAR` must not vary its values.
                for metric in [
                    GlobalMetric::VheaAscender,
                    GlobalMetric::VheaDescender,
                    GlobalMetric::VheaLineGap,
                    GlobalMetric::VheaCaretSlopeRise,
                    GlobalMetric::VheaCaretSlopeRun,
                    GlobalMetric::VheaCaretOffset,
                ] {
                    metrics.set(metric, location.clone(), 0.0);
                }
            }
        }
        metrics.build(&self.metadata.axes)
    }

    fn write_glyph(&self, name: &GlyphName, context: &Context) -> Result<(), Error> {
        let glyph = &self.glyphs[name];
        let drawn = &self.shared.outlines[&glyph.source];
        let mut builder = GlyphBuilder::new(name.clone());
        builder.codepoints.extend(&glyph.codepoints);
        for (location, master) in &self.masters {
            let weights = &self.shared.space.masters[*master].weights;
            if let Some(outline) = Outline::blend(drawn, weights) {
                let instance = outline
                    .to_ir()
                    .map_err(|e| BadGlyph::new(name.clone(), e))?;
                builder.try_add_source(location, instance)?;
            }
        }
        (context.anchors).set(GlyphAnchors::new(name.clone(), Vec::new()));
        context.glyphs.set(builder.build()?);
        Ok(())
    }
}

impl Source for IconSource {
    fn create_static_metadata_work(&self) -> Result<Box<IrWork>, Error> {
        let also_completes = vec![
            WorkId::PreliminaryGlyphOrder,
            WorkId::PreliminaryGdefCategories,
        ];
        Ok(
            self.work(WorkId::StaticMetadata, also_completes, |icons, context| {
                context.static_metadata.set(icons.metadata.clone());
                context.preliminary_glyph_order.set(icons.glyph_order());
                (context.preliminary_gdef_categories).set(PreliminaryGdefCategories::default());
                Ok(())
            }),
        )
    }

    fn create_global_metric_work(&self) -> Result<Box<IrWork>, Error> {
        Ok(
            self.work(WorkId::GlobalMetrics, Vec::new(), |icons, context| {
                context.global_metrics.set(icons.global_metrics()?);
                Ok(())
            }),
        )
    }

    fn create_glyph_ir_work(&self) -> Result<Vec<Box<IrWork>>, Error> {
        Ok((self.0.glyphs.keys().cloned())
            .map(|name| {
                self.work(
                    WorkId::Glyph(name.clone()),
                    vec![WorkId::Anchor(name.clone())],
                    move |icons, context| icons.write_glyph(&name, context),
                )
            })
            .collect())
    }

    fn create_feature_ir_work(&self) -> Result<Box<IrWork>, Error> {
        Ok(self.work(WorkId::Features, Vec::new(), |icons, context| {
            context.features.set(icons.features.clone());
            Ok(())
        }))
    }

    fn create_kerning_locations_ir_work(&self) -> Result<Box<IrWork>, Error> {
        Ok(
            self.work(WorkId::KerningLocations, Vec::new(), |_, context| {
                context.kerning_locations.set(KerningLocations::default());
                Ok(())
            }),
        )
    }

    fn create_kerning_instance_ir_work(
        &self,
        at: NormalizedLocation,
    ) -> Result<Box<IrWork>, Error> {
        Ok(self.work(WorkId::KernInstance(at), Vec::new(), |_, _| Ok(())))
    }

    fn create_color_palette_work(&self) -> Result<Box<IrWork>, Error> {
        Ok(self.work(WorkId::ColorPalettes, Vec::new(), |_, _| Ok(())))
    }

    fn create_color_glyphs_work(&self) -> Result<Box<IrWork>, Error> {
        Ok(self.work(WorkId::PaintGraph, Vec::new(), |_, _| Ok(())))
    }
}

/// A function as a unit of `fontc` work.
struct FnWork<F> {
    id: WorkId,
    also_completes: Vec<WorkId>,
    run: F,
}

impl<F> fmt::Debug for FnWork<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.id)
    }
}

impl<F: Fn(&Context) -> Result<(), Error>> Work<Context, WorkId, Error> for FnWork<F> {
    fn id(&self) -> WorkId {
        self.id.clone()
    }

    fn also_completes(&self) -> Vec<WorkId> {
        self.also_completes.clone()
    }

    fn exec(&self, context: &Context) -> Result<(), Error> {
        (self.run)(context)
    }
}

/// The names that contain the family name.
const FAMILY_NAMES: [NameId; 7] = [
    NameId::FAMILY_NAME,
    NameId::UNIQUE_ID,
    NameId::FULL_NAME,
    NameId::POSTSCRIPT_NAME,
    NameId::TYPOGRAPHIC_FAMILY_NAME,
    NameId::WWS_FAMILY_NAME,
    NameId::VARIATIONS_POSTSCRIPT_NAME_PREFIX,
];

fn font_names(
    font: &Font,
    family_name: Option<&str>,
    flags: SelectionFlags,
) -> HashMap<NameKey, String> {
    let Some(family_name) = family_name else {
        return names(font, None, flags);
    };
    let mut font = font.clone();
    // The rest of these are derived from the family name when they are missing.
    for key in [
        "postscriptFontName",
        "preferredFamilyNames",
        "uniqueID",
        "variationsPostScriptNamePrefix",
        "WWSFamilyName",
    ] {
        font.all_names.remove(key);
    }
    font.custom_parameters
        .name_table_entries
        .retain(|entry| !FAMILY_NAMES.contains(&NameId::new(entry.name_id)));
    let family_names = vec![("dflt".to_owned(), family_name.to_owned())];
    font.all_names
        .insert("familyNames".to_owned(), family_names);
    names(&font, None, flags)
}

fn named_instances(font: &Font, space: &DesignSpace, axes: &Axes) -> Vec<NamedInstance> {
    (font.instances.iter())
        .filter(|instance| instance.type_ == InstanceType::Single && instance.active)
        .filter_map(|instance| {
            let location = design_location(&space.axes, &instance.axes_values);
            let on_axes = (axes.iter())
                .map(|axis| {
                    let at = location.get(axis.tag)?.to_user(&axis.converter);
                    (axis.min..=axis.max)
                        .contains(&at)
                        .then_some((axis.tag, at))
                })
                .collect::<Option<_>>()?;
            space.is_on(axes, &location).then(|| NamedInstance {
                name: instance.name.clone(),
                postscript_name: instance.postscript_name().map(str::to_owned),
                location: on_axes,
            })
        })
        .collect()
}

fn stat_axes(space: &FontSpace, axes: &Axes) -> Vec<StatAxis> {
    (axes.iter())
        .filter_map(|axis| {
            let config = space
                .axes
                .iter()
                .find(|cfg| Tag::new_checked(cfg.tag.as_bytes()).ok() == Some(axis.tag))?;
            let range = axis.min.into_inner()..=axis.max.into_inner();
            let labels = (config.stat.iter())
                .filter_map(|label| {
                    let value = UserCoord::new(label.value).into_inner();
                    range.contains(&value).then(|| AxisValueLabel {
                        name: label.name.clone(),
                        value,
                        min_value: None,
                        max_value: None,
                        linked_value: label
                            .linked
                            .map(|x| UserCoord::new(x).into_inner())
                            .filter(|x| range.contains(x)),
                        elidable: label.elidable,
                        older_sibling: false,
                    })
                })
                .collect();
            Some(StatAxis {
                labels,
                ..StatAxis::from_axis(axis)
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outline::CurveMode;
    use crate::space::{AxisConfig, StatLabelConfig};
    use crate::testing::{source, squares};

    fn shared(raw: &str) -> (Arc<SharedSource>, FontSpace) {
        let mut font = Font::load_from_string(raw).unwrap();
        let target_space = FontSpace {
            axes: vec![
                AxisConfig {
                    tag: "FILL".into(),
                    name: "Fill".into(),
                    min: 0.0,
                    default: 0.0,
                    max: 1.0,
                    map: vec![[0.0, 0.0], [1.0, 100.0]],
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
        let ir_axes = to_ir_axes(&target_space.axes).unwrap();
        let space = DesignSpace::new(&font, &ir_axes, &[]).unwrap();
        font.default_master_idx = space.default_master;
        let outlines = HashMap::from([(
            0,
            Outline::read(&font, &font.glyphs["home"], CurveMode::Fontc).unwrap(),
        )]);
        font.glyphs.clear();
        (
            Arc::new(SharedSource {
                font,
                space,
                outlines,
            }),
            target_space,
        )
    }

    #[test]
    fn disables_feature_generation_and_guards_empty_stat() {
        let raw = source(&squares(&["home"]));
        let (shared, mut target_space) = shared(&raw);
        let icon_source = IconSource::new(
            Arc::clone(&shared),
            &target_space,
            None,
            IndexMap::new(),
            String::new(),
        )
        .unwrap();
        assert_eq!(
            icon_source.0.metadata.misc.feature_generation,
            Some(Vec::new())
        );
        // `StaticMetadata::new` seeds bare variable axes; skipping `set_stat` leaves them
        // unlabeled without setting `elided_fallback_name`.
        assert!(
            icon_source
                .0
                .metadata
                .misc
                .stat_axes
                .iter()
                .all(|axis| axis.labels.is_empty())
        );
        assert!(icon_source.0.metadata.misc.elided_fallback_name.is_none());

        target_space.axes[1].stat.push(StatLabelConfig {
            name: "Regular".into(),
            value: 400.0,
            linked: None,
            elidable: true,
        });
        let with_stat =
            IconSource::new(shared, &target_space, None, IndexMap::new(), String::new()).unwrap();
        assert_eq!(with_stat.0.metadata.misc.stat_axes.len(), 2);
        assert_eq!(with_stat.0.metadata.misc.stat_axes[1].labels.len(), 1);
    }

    #[test]
    fn zeros_vertical_metrics() {
        let raw = source(&squares(&["home"])).replace(
            "id = bold;",
            "customParameters = ({ name = vheaVertAscender; value = 700; }); id = bold;",
        );
        let (shared, target_space) = shared(&raw);
        let icon_source =
            IconSource::new(shared, &target_space, None, IndexMap::new(), String::new()).unwrap();
        let metrics = icon_source.0.global_metrics().unwrap();
        for metric in [
            GlobalMetric::VheaAscender,
            GlobalMetric::VheaDescender,
            GlobalMetric::VheaLineGap,
            GlobalMetric::VheaCaretSlopeRise,
            GlobalMetric::VheaCaretSlopeRun,
            GlobalMetric::VheaCaretOffset,
        ] {
            let (_, deltas) = metrics.iter().find(|(m, _)| **m == metric).unwrap();
            assert!(
                deltas
                    .iter()
                    .all(|(_, vals)| vals.iter().all(|&v| v == 0.0)),
                "{metric:?}: {deltas:?}"
            );
        }
    }
}
