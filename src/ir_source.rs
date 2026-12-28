//! Presents a target to `fontc` as a font source.

use crate::manifest::{Manifest, Target};
use crate::masters::{DesignSpace, design_location, normalize};
use crate::outline::Outline;
use crate::target::{TargetGlyphs, TargetPlan};
use fontdrasil::coords::{NormalizedLocation, UserCoord};
use fontdrasil::orchestration::Work;
use fontdrasil::types::{Axes, GlyphName};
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
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use write_fonts::tables::gasp::{GaspRange, GaspRangeBehavior};
use write_fonts::tables::os2::SelectionFlags;
use write_fonts::types::NameId;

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
        manifest: &Manifest,
        target: &Target,
        plan: TargetPlan,
    ) -> Result<Self, Error> {
        let SharedSource { font, space, .. } = shared.as_ref();
        let TargetPlan {
            axes,
            glyphs,
            variations,
            ligatures,
        } = plan;
        let masters: Vec<_> = (space.masters.iter().enumerate())
            .filter(|(_, master)| space.is_on(&axes, &master.location))
            .map(|(i, master)| (normalize(&axes, &master.location), i))
            .collect();

        let master = font.default_master().ok_or(Error::NoDefaultMaster)?;
        let flags = selection_flags(font, master, None);
        let mut metadata = StaticMetadata::new(
            font.units_per_em,
            font_names(font, target.family_name.as_deref(), flags),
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
        let stat = stat_axes(manifest, &axes);
        if stat.iter().any(|axis| !axis.labels.is_empty()) {
            metadata.set_stat(stat, None)?;
        }
        metadata.variations = variations;
        populate_misc_metadata(&mut metadata.misc, font, master, None, flags)?;
        // `iconc` generates its own ligature FEA; keep source `userData` from enabling `fontc`'s
        // automatic feature writers.
        metadata.misc.feature_generation = Some(Vec::new());
        let is_unhinted = manifest.unhinted && metadata.misc.gasp.is_empty();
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
        let mut source_metrics: Option<Vec<GlobalMetrics>> = None;
        let origin = NormalizedLocation::new();
        for (location, master) in &self.masters {
            if let Some(master) = font.masters.get(*master) {
                populate_master_global_metrics(&mut metrics, location, font, master, None);
            } else {
                // Derived masters come after the ones of the source; blend their global metrics
                // with the same DesignSpace weights used for outlines.
                let drawn = match &source_metrics {
                    Some(drawn) => drawn,
                    None => source_metrics.insert(source_global_metrics(font, &origin)?),
                };
                let weights = &self.shared.space.masters[*master].weights;
                if let Some(first) = drawn.first() {
                    for (&metric, _) in first.iter() {
                        let value: f64 = weights
                            .iter()
                            .map(|&(src, weight)| {
                                drawn[src].get(metric, &origin).into_inner() * weight
                            })
                            .sum();
                        metrics.set(metric, location.clone(), value);
                    }
                }
            }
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

/// Computes the resolved global metrics of each drawn master in `font`.
fn source_global_metrics(
    font: &Font,
    origin: &NormalizedLocation,
) -> Result<Vec<GlobalMetrics>, Error> {
    let empty_axes = Axes::default();
    (font.masters.iter())
        .map(|master| {
            let mut builder = GlobalMetricsBuilder::new();
            populate_master_global_metrics(&mut builder, origin, font, master, None);
            builder.build(&empty_axes)
        })
        .collect()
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

fn stat_axes(manifest: &Manifest, axes: &Axes) -> Vec<StatAxis> {
    (axes.iter())
        .map(|axis| {
            let config = &manifest.axes[&axis.tag];
            let labels = (config.stat.iter())
                .map(|label| AxisValueLabel {
                    name: label.name.clone(),
                    value: label.value.into(),
                    min_value: None,
                    max_value: None,
                    linked_value: label.linked.map(Into::into),
                    elidable: label
                        .elidable
                        .unwrap_or_else(|| UserCoord::new(label.value) == axis.default),
                    older_sibling: label.older_sibling,
                })
                .collect();
            StatAxis {
                labels,
                ..StatAxis::from_axis(axis)
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codepoints::CodepointMap;
    use crate::outline::CurveMode;
    use crate::testing::{manifest, source, squares};
    use serde_json::{Value, json};

    fn icon_source(raw: &str, changes: Value) -> IconSource {
        let mut font = Font::load_from_string(raw).unwrap();
        let manifest = manifest(changes);
        let space = DesignSpace::new(&font, &manifest).unwrap();
        font.default_master_idx = space.default_master;
        let target = &manifest.targets["icons"];
        let plan = TargetPlan::new(&font, &space, &manifest, target, &CodepointMap::new());
        let outlines = HashMap::from([(
            0,
            Outline::read(&font, &font.glyphs["home"], CurveMode::Fontc).unwrap(),
        )]);
        font.glyphs.clear();
        let shared = Arc::new(SharedSource {
            font,
            space,
            outlines,
        });
        IconSource::new(shared, &manifest, target, plan).unwrap()
    }

    #[test]
    fn disables_feature_generation_and_guards_empty_stat() {
        let raw = source(&squares(&["home"]));
        let unlabeled = icon_source(
            &raw,
            json!({
                "axes": {
                    "FILL": { "min": 0, "default": 0, "max": 1, "map": [[0, 0], [1, 100]] },
                    "wght": { "min": 400, "default": 400, "max": 700 },
                }
            }),
        );
        assert_eq!(
            unlabeled.0.metadata.misc.feature_generation,
            Some(Vec::new())
        );
        assert!(
            unlabeled
                .0
                .metadata
                .misc
                .stat_axes
                .iter()
                .all(|axis| axis.labels.is_empty())
        );
        assert!(unlabeled.0.metadata.misc.elided_fallback_name.is_none());

        let labeled = icon_source(&raw, json!({}));
        assert_eq!(labeled.0.metadata.misc.stat_axes[1].labels.len(), 2);
    }

    #[test]
    fn honors_unhinted_and_stat_label_flags() {
        let raw = source(&squares(&["home"]));
        let default = icon_source(&raw, json!({}));
        assert!(default.is_unhinted());
        assert!(!default.0.metadata.misc.gasp.is_empty());

        let hinted = icon_source(
            &raw,
            json!({
                "unhinted": false,
                "axes": {
                    "FILL": { "min": 0, "default": 0, "max": 1, "map": [[0, 0], [1, 100]] },
                    "wght": {
                        "min": 400,
                        "default": 400,
                        "max": 700,
                        "stat": [
                            { "name": "Regular", "value": 400, "elidable": false, "older_sibling": true },
                            { "name": "Bold", "value": 700, "elidable": true },
                        ],
                    },
                },
            }),
        );
        assert!(!hinted.is_unhinted());
        assert!(hinted.0.metadata.misc.gasp.is_empty());
        let labels = &hinted.0.metadata.misc.stat_axes[1].labels;
        assert!(!labels[0].elidable);
        assert!(labels[0].older_sibling);
        assert!(labels[1].elidable);
        assert!(!labels[1].older_sibling);
    }

    #[test]
    fn zeros_vertical_metrics() {
        let raw = source(&squares(&["home"])).replace(
            "id = bold;",
            "customParameters = ({ name = vheaVertAscender; value = 700; }); id = bold;",
        );
        let src = icon_source(&raw, json!({}));
        let metrics = src.0.global_metrics().unwrap();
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

    #[test]
    fn blends_global_metrics_for_derived_masters() {
        let raw = source(&squares(&["home"]))
            .replace(
                "id = regular;",
                "customParameters = ({ name = typoAscender; value = 800; }); id = regular;",
            )
            .replace(
                "id = bold;",
                "customParameters = ({ name = typoAscender; value = 900; }, { name = vheaVertAscender; value = 700; }); id = bold;",
            )
            .replace(
                "id = filled;",
                "customParameters = ({ name = typoAscender; value = 800; }); id = filled;",
            );
        let src = icon_source(
            &raw,
            json!({
                "mappings": {
                    // Weights: 0.5 * Bold (900) + 1.0 * Filled (800) - 0.5 * Regular (800) = 850.
                    "Bold Filled": { "in": { "FILL": 100, "wght": 700 }, "out": { "wght": 550 } },
                },
            }),
        );
        let metrics = src.0.global_metrics().unwrap();
        let bold_filled = &src.0.masters[3].0;
        assert_eq!(
            metrics.get(GlobalMetric::Os2TypoAscender, bold_filled).0,
            850.0
        );
        assert_eq!(metrics.get(GlobalMetric::VheaAscender, bold_filled).0, 0.0);
    }
}
