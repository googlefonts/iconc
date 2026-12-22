//! Pure in-memory multi-target variable icon font compiler pipeline.

use crate::compiler::{BuiltFont, merge_target_aliases, resolve_target_codepoints};
use crate::error::{Error, Result};
use crate::features::{
    AutoVariationRule, LigatureConfig, generate_ligatures_fea, generate_variation_rules,
};
use crate::ir_source::{
    FontSourceBuildArgs, InMemoryFontSource, InMemoryGlyphSpec, MasterGlyphPool,
};
use crate::nam::CodepointMap;
use crate::postprocess::finalize_font_and_clones;
use crate::remove_axis::{collect_dropped_axis_orphans, remove_axes_in_memory};
use crate::space::{
    FontSpace, SpaceRule, clamp_conditions_to_axes, filter_off_point_axis_masters,
    parse_conditions, parse_tag, populate_space_from_source, to_ir_axes, validate_rule_axes,
    validate_surviving_rule_axes,
};
use crate::synth::{
    SynthScratch, build_synth_variation_plan, execute_schedule_for_masters,
    prepare_synth_space_in_memory,
};
use crate::tt_convert::{CurveHandling, CurveMode, convert_glyph_masters};
use font_types::Tag;
use fontdrasil::coords::DesignLocation;
use fontdrasil::types::Axes;
use fontir::ir::GlyphInstance;
use glyphs_reader::Font;
use rayon::prelude::*;
use regex::RegexSet;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;

/// First-class `name`-table rename clone emitted directly from a compiled base target's bytes
/// without re-running `fontc`.
#[derive(Clone, Debug)]
pub(crate) struct CloneTargetSpec {
    pub label: String,
    pub output_path: PathBuf,
    pub family_name: String,
}

/// Specification for one compiled output variable font plus any rename clones derived from it.
#[derive(Clone, Debug)]
pub(crate) struct FontTargetSpec {
    pub label: String,
    pub output_path: PathBuf,
    /// When `false`, the base target is compiled only to feed `clones` and is not emitted itself.
    pub emit_base: bool,
    pub drop_axes: Vec<String>,
    pub glyphs: Vec<InMemoryGlyphSpec>,
    /// When `true`, alias codepoint merging is deferred until after `drop_axes` orphan pruning so
    /// aliases neither keep unencoded dropped-rule RHS glyphs alive nor get removed when targeting
    /// pruned orphans.
    pub defer_alias_merge: bool,
    pub excluded_glyphs: HashSet<String>,
    pub exclude_regex: Option<RegexSet>,
    pub family_name: Option<String>,
    pub clones: Vec<CloneTargetSpec>,
}

/// Complete multi-target compilation plan for one loaded source font.
#[derive(Clone, Debug)]
pub(crate) struct BuildPlan {
    pub space: FontSpace,
    pub parallel_fonts: usize,
    pub ligatures: Option<LigatureConfig>,
    pub raw_codepoints: Option<Arc<CodepointMap>>,
    pub auto_rules: Vec<AutoVariationRule>,
    pub targets: Vec<FontTargetSpec>,
}

struct TargetPrepContext<'a> {
    source: &'a Font,
    base_space: &'a FontSpace,
    ligatures: Option<&'a LigatureConfig>,
    raw_codepoints: Option<&'a CodepointMap>,
    auto_rules: &'a [AutoVariationRule],
    master_order: &'a [usize],
    loaded: &'a LoadedMasterPool,
}

struct ProcessedGlyph {
    masters: Vec<Option<GlyphInstance>>,
    curve_handling: Option<CurveHandling>,
}

#[derive(Default)]
struct PoolStats {
    glyphs_processed: usize,
    curves_quadratic: usize,
    curves_cubic: usize,
}

struct LoadedMasterPool {
    total_masters: usize,
    glyph_pool: Arc<MasterGlyphPool>,
    stats: PoolStats,
}

struct CompiledJob {
    label: String,
    output_path: PathBuf,
    emit_base: bool,
    add_nonhinting_prep: bool,
    is_full_axis: bool,
    ir_source: InMemoryFontSource,
    clones: Vec<CloneTargetSpec>,
}

/// Compiles all targets in `plan` from `source` purely in memory, invoking `on_font` **on the
/// calling thread** as soon as each font finishes compiling so buffers can be streamed immediately
/// without holding every compiled `.ttf` in memory at once.
pub(crate) fn compile_plan_streaming<F>(
    source: Font,
    plan: BuildPlan,
    curve_mode: CurveMode,
    on_font: F,
) -> Result<()>
where
    F: FnMut(BuiltFont) -> Result<()>,
{
    let t_total = Instant::now();
    if plan.targets.is_empty() {
        return Ok(());
    }

    let BuildPlan {
        mut space,
        parallel_fonts,
        ligatures,
        raw_codepoints,
        auto_rules,
        targets,
    } = plan;
    let master_order = populate_space_from_source(&mut space, &source)?;
    if !auto_rules.is_empty() {
        let parsed_auto: Vec<SpaceRule> = auto_rules
            .iter()
            .map(|r| {
                Ok(SpaceRule {
                    conditions: parse_conditions(&r.conditions)?,
                    substitutions: Vec::new(),
                })
            })
            .collect::<Result<_>>()?;
        validate_rule_axes(&parsed_auto, &space.axes)?;
    }
    let needed_glyphs = collect_needed_glyph_indices(&targets, source.glyph_order.len())?;

    let num_authored = space.sources.len();
    let synth_locs = prepare_synth_space_in_memory(&mut space)?;

    let t_pool = Instant::now();
    let loaded = load_and_synthesize_master_pool(
        &source,
        &space,
        &master_order,
        num_authored,
        &synth_locs,
        &needed_glyphs,
        curve_mode,
    )?;
    log_step(
        &t_total,
        "POOL",
        &format!(
            "Loaded {} masters + synthesized {} masters across {}/{} glyphs in {:.2}s \
             (curves: {} quadratic, {} cubic for fontc)",
            num_authored,
            synth_locs.len(),
            loaded.stats.glyphs_processed,
            source.glyph_order.len(),
            t_pool.elapsed().as_secs_f64(),
            loaded.stats.curves_quadratic,
            loaded.stats.curves_cubic,
        ),
    );

    let t_prep = Instant::now();
    let prep_ctx = TargetPrepContext {
        source: &source,
        base_space: &space,
        ligatures: ligatures.as_ref(),
        raw_codepoints: raw_codepoints.as_deref(),
        auto_rules: &auto_rules,
        master_order: &master_order,
        loaded: &loaded,
    };
    let jobs: Vec<CompiledJob> = targets
        .into_par_iter()
        .map(|target| prepare_target_job(target, &prep_ctx))
        .collect::<Result<_>>()?;
    log_step(
        &t_total,
        "PREP",
        &format!(
            "Prepared {} in-memory compilation job(s) in {:.3}s",
            jobs.len(),
            t_prep.elapsed().as_secs_f64(),
        ),
    );
    drop(source);
    drop(raw_codepoints);
    drop(loaded);

    execute_jobs_streaming(parallel_fonts, jobs, &t_total, on_font)
}

fn collect_needed_glyph_indices(
    targets: &[FontTargetSpec],
    total_glyphs: usize,
) -> Result<Vec<bool>> {
    let mut needed = vec![false; total_glyphs];
    for glyph in targets.iter().flat_map(|t| &t.glyphs) {
        let slot = needed.get_mut(glyph.orig_glyph_idx).ok_or_else(|| {
            Error::InvalidConfig(format!(
                "Target glyph '{}' references out-of-bounds source index {} \
                 (source has {total_glyphs} glyphs)",
                glyph.glyph_name, glyph.orig_glyph_idx
            ))
        })?;
        *slot = true;
    }
    Ok(needed)
}

fn load_and_synthesize_master_pool(
    font: &Font,
    space: &FontSpace,
    master_order: &[usize],
    num_authored: usize,
    synth_locs: &[DesignLocation],
    needed_glyphs: &[bool],
    curve_mode: CurveMode,
) -> Result<LoadedMasterPool> {
    let total_masters = num_authored + synth_locs.len();
    let synth_plan = if synth_locs.is_empty() {
        None
    } else {
        let axes = to_ir_axes(&space.axes).map_err(|e| Error::Fontc(e.to_string()))?;
        let source_locations: Vec<DesignLocation> = space.sources[..num_authored]
            .iter()
            .map(|s| s.location.clone())
            .collect();
        Some(build_synth_variation_plan(
            &axes,
            &source_locations,
            synth_locs,
        )?)
    };

    let processed: Vec<ProcessedGlyph> = font
        .glyph_order
        .par_iter()
        .enumerate()
        .map_init(SynthScratch::default, |scratch, (idx, glyph_name)| {
            if !needed_glyphs[idx] {
                return Ok(ProcessedGlyph {
                    masters: Vec::new(),
                    curve_handling: None,
                });
            }
            let (mut masters, curve_handling) =
                convert_glyph_masters(font, glyph_name.as_str(), master_order, curve_mode)?;
            if let Some(synth) = synth_plan.as_ref() {
                let synth_masters =
                    execute_schedule_for_masters(synth, glyph_name.as_str(), &masters, scratch)?;
                masters.reserve(synth_masters.len());
                masters.extend(synth_masters.into_iter().map(Some));
            }
            Ok(ProcessedGlyph {
                masters,
                curve_handling: Some(curve_handling),
            })
        })
        .collect::<Result<_>>()?;

    let stats = processed.iter().filter_map(|p| p.curve_handling).fold(
        PoolStats::default(),
        |acc, handling| PoolStats {
            glyphs_processed: acc.glyphs_processed + 1,
            curves_quadratic: acc.curves_quadratic
                + usize::from(matches!(handling, CurveHandling::Quadratic)),
            curves_cubic: acc.curves_cubic + usize::from(matches!(handling, CurveHandling::Cubic)),
        },
    );
    let glyph_pool: MasterGlyphPool = processed.into_iter().map(|p| p.masters).collect();
    Ok(LoadedMasterPool {
        total_masters,
        glyph_pool: Arc::new(glyph_pool),
        stats,
    })
}

fn prepare_target_job(target: FontTargetSpec, ctx: &TargetPrepContext<'_>) -> Result<CompiledJob> {
    let FontTargetSpec {
        label,
        output_path,
        emit_base,
        drop_axes: raw_drop_axes,
        mut glyphs,
        defer_alias_merge,
        excluded_glyphs,
        exclude_regex,
        family_name,
        clones,
    } = target;

    let mut target_space = ctx.base_space.clone();
    let drop_axes = resolve_drop_axes(&raw_drop_axes)?;
    let is_full_axis = drop_axes.is_empty();

    resolve_target_rules(&mut target_space, ctx.auto_rules, &glyphs, &drop_axes)?;

    filter_off_point_axis_masters(&mut target_space, &drop_axes)?;

    if !drop_axes.is_empty() {
        let encoded: HashSet<&str> = glyphs
            .iter()
            .filter(|s| !s.codepoints.is_empty())
            .map(|s| s.glyph_name.as_str())
            .collect();
        let orphans = collect_dropped_axis_orphans(&target_space, &drop_axes, &encoded);
        remove_axes_in_memory(&mut target_space, &drop_axes)?;
        if !orphans.is_empty() {
            for spec in glyphs
                .iter_mut()
                .filter(|s| orphans.contains(s.glyph_name.as_str()))
            {
                spec.export = false;
            }
        }
    }

    let features_fea = build_target_ligatures_fea(
        ctx,
        &mut glyphs,
        defer_alias_merge,
        &excluded_glyphs,
        exclude_regex.as_ref(),
    );

    validate_surviving_rule_axes(&target_space.rules, &target_space.axes)?;

    let ir_source = InMemoryFontSource::try_new(FontSourceBuildArgs {
        source: ctx.source,
        diag_path: &output_path,
        family_name_override: family_name.as_deref(),
        space: &target_space,
        master_order: ctx.master_order,
        total_masters: ctx.loaded.total_masters,
        glyph_pool: Arc::clone(&ctx.loaded.glyph_pool),
        glyph_specs: glyphs,
        fea_content: features_fea,
    })?;

    let add_nonhinting_prep = ir_source.uses_default_gasp();
    Ok(CompiledJob {
        label,
        output_path,
        emit_base,
        add_nonhinting_prep,
        is_full_axis,
        ir_source,
        clones,
    })
}

fn build_target_ligatures_fea(
    ctx: &TargetPrepContext<'_>,
    glyphs: &mut [InMemoryGlyphSpec],
    defer_alias_merge: bool,
    excluded_glyphs: &HashSet<String>,
    exclude_regex: Option<&RegexSet>,
) -> String {
    let Some(cfg) = ctx.ligatures else {
        return String::new();
    };
    let excluded: HashSet<&str> = excluded_glyphs.iter().map(String::as_str).collect();
    if defer_alias_merge
        && !cfg.aliases.is_empty()
        && let Some(base) = ctx.raw_codepoints
    {
        let (merged, removed) = merge_target_aliases(
            base,
            cfg,
            &excluded,
            exclude_regex,
            glyphs
                .iter()
                .filter(|g| g.export)
                .map(|g| g.glyph_name.as_str()),
        );
        if !removed.is_empty() {
            for spec in glyphs.iter_mut().filter(|g| g.export) {
                let source_name = ctx.source.glyph_order[spec.orig_glyph_idx].as_str();
                spec.codepoints = resolve_target_codepoints(
                    spec.glyph_name.as_str(),
                    source_name,
                    ctx.source,
                    Some(base),
                    Some(&merged),
                    Some(&removed),
                );
            }
        }
    }
    let exported: Vec<&str> = glyphs
        .iter()
        .filter(|g| g.export)
        .map(|g| g.glyph_name.as_str())
        .collect();
    generate_ligatures_fea(&exported, cfg, &excluded, exclude_regex)
}

fn resolve_target_rules(
    target_space: &mut FontSpace,
    auto_rules: &[AutoVariationRule],
    glyphs: &[InMemoryGlyphSpec],
    drop_axes: &[Tag],
) -> Result<()> {
    if target_space.rules.is_empty() && auto_rules.is_empty() {
        return Ok(());
    }
    let ir_axes =
        to_ir_axes(&target_space.axes).map_err(|e| Error::InvalidConfig(e.to_string()))?;

    if !target_space.rules.is_empty() {
        let exported: HashSet<&str> = glyphs
            .iter()
            .filter(|s| s.export)
            .map(|s| s.glyph_name.as_str())
            .collect();
        for rule in &mut target_space.rules {
            rule.substitutions.retain(|(from, to)| {
                exported.contains(from.as_str()) && exported.contains(to.as_str())
            });
        }
        target_space
            .rules
            .retain(|rule| !rule.substitutions.is_empty());
        target_space.rules = clamp_space_rules(std::mem::take(&mut target_space.rules), &ir_axes)?;
    }

    if !auto_rules.is_empty() {
        let mut surviving_auto = Vec::with_capacity(auto_rules.len());
        let mut dropped_auto = Vec::new();
        for rule in auto_rules {
            let parsed = parse_conditions(&rule.conditions)?;
            let Some(clamped) = clamp_conditions_to_axes(&parsed, &ir_axes)? else {
                continue;
            };
            if !drop_axes.is_empty() && clamped.iter().any(|(tag, _, _)| drop_axes.contains(tag)) {
                dropped_auto.push(rule.clone());
            } else {
                surviving_auto.push(rule.clone());
            }
        }
        if surviving_auto.is_empty() && dropped_auto.is_empty() {
            return Ok(());
        }
        let active_manual_bases: HashSet<&str> = target_space
            .rules
            .iter()
            .filter(|rule| {
                rule.conditions
                    .iter()
                    .all(|(tag, _, _)| !drop_axes.contains(tag))
            })
            .flat_map(|rule| rule.substitutions.iter().map(|(from, _)| from.as_str()))
            .collect();
        let exported_names: Vec<&str> = glyphs
            .iter()
            .filter(|s| s.export)
            .map(|s| s.glyph_name.as_str())
            .collect();
        let mut combined =
            generate_variation_rules(&exported_names, &surviving_auto, &active_manual_bases)?;
        if !dropped_auto.is_empty() {
            // Run dropped-axis auto rules afterward so they cannot steal suffixes from surviving
            // rules while still supplying unencoded RHS glyphs for orphan pruning.
            combined.extend(generate_variation_rules(
                &exported_names,
                &dropped_auto,
                &active_manual_bases,
            )?);
        }
        let mut combined = clamp_space_rules(combined, &ir_axes)?;
        combined.extend(std::mem::take(&mut target_space.rules));
        target_space.rules = combined;
    }

    Ok(())
}

fn clamp_space_rules(rules: Vec<SpaceRule>, axes: &Axes) -> Result<Vec<SpaceRule>> {
    rules
        .into_iter()
        .filter_map(
            |rule| match clamp_conditions_to_axes(&rule.conditions, axes) {
                Ok(Some(conditions)) => Some(Ok(SpaceRule { conditions, ..rule })),
                Ok(None) => None,
                Err(err) => Some(Err(err)),
            },
        )
        .collect()
}

fn resolve_drop_axes(raw_axes: &[String]) -> Result<Vec<Tag>> {
    let mut seen: HashSet<Tag> = HashSet::with_capacity(raw_axes.len());
    raw_axes
        .iter()
        .map(|s| {
            let tag = parse_tag(s)?;
            if !seen.insert(tag) {
                return Err(Error::InvalidConfig(format!(
                    "Duplicate axis tag '{s}' in 'drop_axes'"
                )));
            }
            Ok(tag)
        })
        .collect()
}

fn execute_jobs_streaming<F>(
    parallel_fonts: usize,
    mut jobs: Vec<CompiledJob>,
    t_total: &Instant,
    mut on_font: F,
) -> Result<()>
where
    F: FnMut(BuiltFont) -> Result<()>,
{
    jobs.sort_by_key(|j| !j.is_full_axis);
    let concurrency = parallel_fonts.max(1).min(jobs.len());
    log_step(
        t_total,
        "SCHED",
        &format!(
            "Compiling {} font(s) with parallel_fonts={concurrency}",
            jobs.len()
        ),
    );

    if concurrency == 1 {
        for job in jobs {
            for font in run_job_catching_panic(job, t_total)? {
                on_font(font)?;
            }
        }
        return Ok(());
    }

    let queue = Mutex::new(jobs.into_iter());
    let cancelled = AtomicBool::new(false);
    let (tx, rx) = mpsc::sync_channel::<Result<BuiltFont>>(concurrency);

    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..concurrency)
            .map(|_| {
                let worker_tx = tx.clone();
                let (queue_ref, cancelled_ref) = (&queue, &cancelled);
                scope.spawn(move || {
                    struct CancelOnPanic<'a>(&'a AtomicBool);
                    impl Drop for CancelOnPanic<'_> {
                        fn drop(&mut self) {
                            if std::thread::panicking() {
                                self.0.store(true, Ordering::Release);
                            }
                        }
                    }
                    let _cancel_guard = CancelOnPanic(cancelled_ref);
                    while !cancelled_ref.load(Ordering::Acquire) {
                        let Some(job) = queue_ref.lock().ok().and_then(|mut g| g.next()) else {
                            break;
                        };
                        match run_job_catching_panic(job, t_total) {
                            Ok(fonts) => {
                                for font in fonts {
                                    if cancelled_ref.load(Ordering::Acquire)
                                        || worker_tx.send(Ok(font)).is_err()
                                    {
                                        cancelled_ref.store(true, Ordering::Release);
                                        return;
                                    }
                                }
                            }
                            Err(err) => {
                                cancelled_ref.store(true, Ordering::Release);
                                let _ = worker_tx.send(Err(err));
                                return;
                            }
                        }
                    }
                })
            })
            .collect();
        drop(tx);

        // Drop `rx` before joining workers so any worker blocked in `send` unblocks on error.
        let stream_result = rx.into_iter().try_for_each(|msg| {
            msg.and_then(&mut on_font)
                .inspect_err(|_| cancelled.store(true, Ordering::Release))
        });
        let first_panic = workers
            .into_iter()
            .fold(None, |acc, handle| acc.or_else(|| handle.join().err()));

        stream_result?;
        if let Some(payload) = first_panic {
            return Err(Error::Panic(panic_payload_message(payload.as_ref())));
        }
        Ok(())
    })
}

fn run_job_catching_panic(job: CompiledJob, t_total: &Instant) -> Result<Vec<BuiltFont>> {
    catch_job_panic(|| run_single_job(job, t_total))
}

fn catch_job_panic<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(res) => res,
        Err(payload) => Err(Error::Panic(panic_payload_message(payload.as_ref()))),
    }
}

fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(&s) = payload.downcast_ref::<&str>() {
        s.to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic payload".to_owned()
    }
}

fn run_single_job(job: CompiledJob, t_total: &Instant) -> Result<Vec<BuiltFont>> {
    let CompiledJob {
        label,
        output_path,
        emit_base,
        add_nonhinting_prep,
        ir_source,
        clones,
        ..
    } = job;

    let t_fc = Instant::now();
    let raw_bytes = fontc::generate_font(Box::new(ir_source), fontc::Options::default())
        .map_err(|err| Error::Fontc(format!("{}: {err}", output_path.display())))?;
    let fontc_secs = t_fc.elapsed().as_secs_f64();

    let t_post = Instant::now();
    let built = finalize_font_and_clones(
        &raw_bytes,
        &label,
        &output_path,
        emit_base,
        add_nonhinting_prep,
        &clones,
    )?;
    let post_secs = t_post.elapsed().as_secs_f64();

    let primary = built
        .iter()
        .find(|f| f.output_path == output_path)
        .or_else(|| built.first());
    let fname = primary
        .and_then(|f| f.output_path.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or(&label);
    let log_label = primary.map_or(label.as_str(), |f| f.label.as_str());
    let base_bytes = primary.map_or(raw_bytes.len(), |f| f.bytes.len());
    let tenths_mb = base_bytes.saturating_mul(10).saturating_add(524_288) / 1_048_576;
    log_step(
        t_total,
        log_label,
        &format!(
            "Built {} ({}.{} MB) — fontc={:.2}s, post={:.3}s",
            fname,
            tenths_mb / 10,
            tenths_mb % 10,
            fontc_secs,
            post_secs,
        ),
    );
    Ok(built)
}

fn log_step(t_total: &Instant, tag: &str, message: &str) {
    let secs = t_total.elapsed().as_secs_f64();
    log::info!("[{secs:6.2}s] [{tag}] {message}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::space::AxisConfig;

    #[test]
    fn test_resolve_drop_axes_rejects_whitespace_and_duplicates() {
        assert_eq!(
            resolve_drop_axes(&["FILL".to_owned(), "ab".to_owned()]).unwrap(),
            vec![Tag::new(b"FILL"), Tag::new(b"ab  ")]
        );
        assert_eq!(
            resolve_drop_axes(&["ab  ".to_owned()]).unwrap(),
            vec![Tag::new(b"ab  ")]
        );
        for bad in [
            [" FILL"].as_slice(),
            ["FILL "].as_slice(),
            [""].as_slice(),
            ["   "].as_slice(),
        ] {
            let input: Vec<String> = bad.iter().map(|&s| s.to_owned()).collect();
            assert!(resolve_drop_axes(&input).is_err(), "expected err: {bad:?}");
        }
        for dup in [["FILL", "FILL"], ["ab", "ab  "], ["ab  ", "ab"]] {
            let input: Vec<String> = dup.iter().map(|&s| s.to_owned()).collect();
            let err = resolve_drop_axes(&input).expect_err("expected duplicate err");
            assert!(
                err.to_string().contains("Duplicate axis tag"),
                "got {err} for {dup:?}"
            );
        }
    }

    fn glyph_spec(name: &str, idx: usize, cp: Option<u32>) -> InMemoryGlyphSpec {
        InMemoryGlyphSpec {
            codepoints: cp.into_iter().collect(),
            glyph_name: fontdrasil::types::GlyphName::from(name),
            orig_glyph_idx: idx,
            export: true,
        }
    }

    fn fill_wght_space() -> FontSpace {
        FontSpace {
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
                    map: vec![[400.0, 80.0], [700.0, 126.0]],
                    stat: Vec::new(),
                },
            ],
            ..FontSpace::default()
        }
    }

    #[test]
    fn test_resolve_target_rules_drops_out_of_range_before_auto_and_orphans() {
        use fontdrasil::types::GlyphName;
        use indexmap::IndexMap;

        let fill = Tag::new(b"FILL");
        let wght = Tag::new(b"wght");
        let glyphs = vec![
            glyph_spec("home", 0, Some(0xE88A)),
            glyph_spec("home.fill", 1, None),
            glyph_spec("home.bold", 2, None),
        ];

        // 1. Wholly out-of-range manual rule does not block auto rules; earlier wholly
        //    out-of-range auto rule does not claim `.bold` from a later in-range auto rule;
        //    surviving auto rule conditions are clamped to axis design range.
        let mut space = fill_wght_space();
        space.rules = vec![SpaceRule {
            conditions: vec![(fill, Some(150.0), Some(200.0))],
            substitutions: vec![(GlyphName::from("home"), GlyphName::from("home.fill"))],
        }];
        let auto_rules = vec![
            AutoVariationRule {
                conditions: IndexMap::from([("wght".to_owned(), [Some(999.0), Some(1000.0)])]),
                substitutions: IndexMap::from([("bold".to_owned(), None)]),
            },
            AutoVariationRule {
                conditions: IndexMap::from([("wght".to_owned(), [Some(100.0), Some(500.0)])]),
                substitutions: IndexMap::from([("bold".to_owned(), None)]),
            },
        ];
        resolve_target_rules(&mut space, &auto_rules, &glyphs, &[]).unwrap();
        assert_eq!(space.rules.len(), 1);
        assert_eq!(
            space.rules[0].conditions,
            vec![(wght, Some(100.0), Some(126.0))]
        );
        assert_eq!(
            space.rules[0].substitutions,
            vec![(GlyphName::from("home"), GlyphName::from("home.bold"))]
        );

        // 2. Wholly out-of-range surviving-axis rule does not shield dropped-axis orphans.
        let mut orphan_space = fill_wght_space();
        orphan_space.rules = vec![
            SpaceRule {
                conditions: vec![(fill, Some(99.0), None)],
                substitutions: vec![(GlyphName::from("home"), GlyphName::from("home.fill"))],
            },
            SpaceRule {
                conditions: vec![(wght, Some(999.0), None)],
                substitutions: vec![(GlyphName::from("home"), GlyphName::from("home.fill"))],
            },
        ];
        resolve_target_rules(&mut orphan_space, &[], &glyphs, &[fill]).unwrap();
        let encoded = HashSet::from(["home"]);
        assert_eq!(
            collect_dropped_axis_orphans(&orphan_space, &[fill], &encoded),
            HashSet::from(["home.fill".to_owned()])
        );

        // 3. Wholly out-of-range rule combining a point axis is dropped before validation.
        let mut point_space = fill_wght_space();
        point_space.axes[0].max = 0.0;
        point_space.axes[0].map = vec![[0.0, 0.0]];
        point_space.rules = vec![SpaceRule {
            conditions: vec![
                (fill, Some(0.0), Some(0.0)),
                (wght, Some(999.0), Some(1000.0)),
            ],
            substitutions: vec![(GlyphName::from("home"), GlyphName::from("home.fill"))],
        }];
        resolve_target_rules(&mut point_space, &[], &glyphs, &[]).unwrap();
        assert!(point_space.rules.is_empty());
        assert!(validate_surviving_rule_axes(&point_space.rules, &point_space.axes).is_ok());

        // 4. Unknown axis error in auto rule is preserved even when another condition is empty.
        let mut bad_space = fill_wght_space();
        let bad_auto = vec![AutoVariationRule {
            conditions: IndexMap::from([
                ("wght".to_owned(), [Some(999.0), Some(1000.0)]),
                ("NOPE".to_owned(), [Some(0.0), Some(1.0)]),
            ]),
            substitutions: IndexMap::from([("bold".to_owned(), None)]),
        }];
        assert!(resolve_target_rules(&mut bad_space, &bad_auto, &glyphs, &[]).is_err());
    }

    #[test]
    fn test_catch_job_panic_returns_error_instead_of_unwinding() {
        let str_err = catch_job_panic::<()>(|| panic!("boom")).expect_err("str panic");
        assert!(matches!(str_err, Error::Panic(ref m) if m == "boom"));

        let owned_err = catch_job_panic::<()>(|| panic!("code {}", 42)).expect_err("String panic");
        assert!(matches!(owned_err, Error::Panic(ref m) if m == "code 42"));
    }
}
