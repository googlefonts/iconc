//! Pure in-memory multi-target variable icon font compiler pipeline.

use crate::compiler::BuiltFont;
use crate::error::{Error, Result};
use crate::features::{
    AutoVariationRule, LigatureConfig, generate_ligatures_fea, generate_variation_rules,
};
use crate::ir_source::{
    FontSourceBuildArgs, InMemoryFontSource, InMemoryGlyphSpec, MasterGlyphPool,
};
use crate::outline::{CurveMode, Outline, has_ignored_parts};
use crate::remove_axis::{collect_dropped_axis_orphans, remove_axis_in_memory};
use crate::space::{
    FontSpace, SpaceRule, parse_conditions, parse_tag, populate_space_from_source, to_ir_axes,
    validate_rule_axes, validate_surviving_rule_axes,
};
use crate::synth::{
    SynthScratch, build_synth_variation_plan, execute_schedule_for_masters,
    prepare_synth_space_in_memory,
};
use fontdrasil::coords::DesignLocation;
use fontdrasil::types::Tag;
use fontir::ir::GlyphInstance;
use glyphs_reader::Font;
use rayon::prelude::*;
use regex::RegexSet;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;
use write_fonts::FontBuilder;
use write_fonts::read::FontRef;

/// `PUSHW 511, SCANCTRL, PUSHB 4, SCANTYPE`: keeps thin strokes from breaking up at small sizes.
/// Same as `gftools fix-nonhinting`.
const UNHINTED_PREP: [u8; 7] = [0xB8, 0x01, 0xFF, 0x85, 0xB0, 0x04, 0x8D];

/// Specification for one compiled output variable font.
#[derive(Clone, Debug)]
pub(crate) struct FontTargetSpec {
    pub label: String,
    pub output_path: PathBuf,
    pub drop_axes: Vec<String>,
    pub glyphs: Vec<InMemoryGlyphSpec>,
    pub excluded_glyphs: HashSet<String>,
    pub exclude_regex: Option<RegexSet>,
    pub family_name: Option<String>,
}

/// Complete multi-target compilation plan for one loaded source font.
#[derive(Clone, Debug)]
pub(crate) struct BuildPlan {
    pub space: FontSpace,
    pub parallel_fonts: usize,
    pub ligatures: Option<LigatureConfig>,
    pub auto_rules: Vec<AutoVariationRule>,
    pub targets: Vec<FontTargetSpec>,
}

struct ProcessedGlyph {
    masters: Vec<Option<GlyphInstance>>,
    processed: bool,
}

struct LoadedMasterPool {
    total_masters: usize,
    glyph_pool: Arc<MasterGlyphPool>,
    glyphs_processed: usize,
}

struct CompiledJob {
    label: String,
    output_path: PathBuf,
    add_nonhinting_prep: bool,
    is_full_axis: bool,
    ir_source: InMemoryFontSource,
}

/// Compiles all targets in `plan` from `source` purely in memory, invoking `on_font` **on the
/// calling thread** as soon as each font finishes compiling so buffers can be streamed immediately
/// without holding every compiled `.ttf` in memory at once.
pub(crate) fn compile_plan_streaming<F>(
    source: &Font,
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
        auto_rules,
        targets,
    } = plan;
    let master_order = populate_space_from_source(&mut space, source)?;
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
        source,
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
            "Loaded {} masters + synthesized {} masters across {}/{} glyphs in {:.2}s",
            num_authored,
            synth_locs.len(),
            loaded.glyphs_processed,
            source.glyph_order.len(),
            t_pool.elapsed().as_secs_f64(),
        ),
    );

    let t_prep = Instant::now();
    let jobs: Vec<CompiledJob> = targets
        .into_par_iter()
        .map(|target| {
            prepare_target_job(
                target,
                source,
                &space,
                ligatures.as_ref(),
                &auto_rules,
                &master_order,
                &loaded,
            )
        })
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

    let mut ignored: Vec<&str> = font
        .glyph_order
        .iter()
        .enumerate()
        .filter(|&(idx, _)| needed_glyphs[idx])
        .filter_map(|(_, name)| font.glyphs.get(name.as_str()))
        .filter(|glyph| has_ignored_parts(glyph))
        .map(|glyph| glyph.name.as_str())
        .collect();
    if !ignored.is_empty() {
        ignored.sort_unstable();
        log::warn!("open paths and alternate layers are left out: {ignored:?}");
    }

    let processed: Vec<ProcessedGlyph> = font
        .glyph_order
        .par_iter()
        .enumerate()
        .map_init(SynthScratch::default, |scratch, (idx, glyph_name)| {
            if !needed_glyphs[idx] {
                return Ok(ProcessedGlyph {
                    masters: Vec::new(),
                    processed: false,
                });
            }
            let glyph = font.glyphs.get(glyph_name.as_str()).ok_or_else(|| {
                Error::InvalidConfig(format!(
                    "Glyph '{glyph_name}' listed in glyph order not found in glyphs"
                ))
            })?;
            let outlines = Outline::read(font, glyph, curve_mode)?;
            let mut masters: Vec<Option<GlyphInstance>> = master_order
                .iter()
                .map(|&src_m| {
                    outlines[src_m]
                        .as_ref()
                        .map(|outline| {
                            outline.to_ir().map_err(|e| {
                                Error::InvalidSource(format!("invalid path in '{glyph_name}': {e}"))
                            })
                        })
                        .transpose()
                })
                .collect::<Result<_>>()?;
            if let Some(synth) = synth_plan.as_ref() {
                let synth_masters =
                    execute_schedule_for_masters(synth, glyph_name.as_str(), &masters, scratch)?;
                masters.reserve(synth_masters.len());
                masters.extend(synth_masters.into_iter().map(Some));
            }
            Ok(ProcessedGlyph {
                masters,
                processed: true,
            })
        })
        .collect::<Result<_>>()?;

    let glyphs_processed = processed.iter().filter(|p| p.processed).count();
    let glyph_pool: MasterGlyphPool = processed.into_iter().map(|p| p.masters).collect();
    Ok(LoadedMasterPool {
        total_masters,
        glyph_pool: Arc::new(glyph_pool),
        glyphs_processed,
    })
}

fn prepare_target_job(
    target: FontTargetSpec,
    source: &Font,
    base_space: &FontSpace,
    ligatures: Option<&LigatureConfig>,
    auto_rules: &[AutoVariationRule],
    master_order: &[usize],
    loaded: &LoadedMasterPool,
) -> Result<CompiledJob> {
    let FontTargetSpec {
        label,
        output_path,
        drop_axes: raw_drop_axes,
        mut glyphs,
        excluded_glyphs,
        exclude_regex,
        family_name,
    } = target;

    let mut target_space = base_space.clone();
    let drop_axes = resolve_drop_axes(&raw_drop_axes)?;
    let is_full_axis = drop_axes.is_empty();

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
    }

    if !auto_rules.is_empty() {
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
        let mut combined = if drop_axes.is_empty() {
            generate_variation_rules(&exported_names, auto_rules, &active_manual_bases)?
        } else {
            let (dropped_auto, surviving_auto): (Vec<_>, Vec<_>) =
                auto_rules.iter().cloned().partition(|rule| {
                    rule.conditions
                        .keys()
                        .any(|tag| parse_tag(tag).ok().is_some_and(|t| drop_axes.contains(&t)))
                });
            let mut rules =
                generate_variation_rules(&exported_names, &surviving_auto, &active_manual_bases)?;
            // Run dropped-axis auto rules afterward so they cannot steal suffixes from surviving
            // rules while still supplying unencoded RHS glyphs for orphan pruning.
            rules.extend(generate_variation_rules(
                &exported_names,
                &dropped_auto,
                &active_manual_bases,
            )?);
            rules
        };
        combined.extend(target_space.rules);
        target_space.rules = combined;
    }

    if !drop_axes.is_empty() {
        let encoded: HashSet<&str> = glyphs
            .iter()
            .filter(|s| !s.codepoints.is_empty())
            .map(|s| s.glyph_name.as_str())
            .collect();
        let orphans = collect_dropped_axis_orphans(&target_space, &drop_axes, &encoded);
        for &axis_tag in &drop_axes {
            remove_axis_in_memory(&mut target_space, axis_tag)?;
        }
        if !orphans.is_empty() {
            for spec in glyphs
                .iter_mut()
                .filter(|s| orphans.contains(s.glyph_name.as_str()))
            {
                spec.export = false;
            }
        }
    }

    let features_fea = ligatures
        .map(|cfg| {
            let exported: Vec<&str> = glyphs
                .iter()
                .filter(|g| g.export)
                .map(|g| g.glyph_name.as_str())
                .collect();
            let excluded: HashSet<&str> = excluded_glyphs.iter().map(String::as_str).collect();
            generate_ligatures_fea(&exported, cfg, &excluded, exclude_regex.as_ref())
        })
        .unwrap_or_default();

    validate_surviving_rule_axes(&target_space.rules, &target_space.axes)?;

    let ir_source = InMemoryFontSource::try_new(FontSourceBuildArgs {
        source,
        diag_path: &output_path,
        family_name_override: family_name.as_deref(),
        space: &target_space,
        master_order,
        total_masters: loaded.total_masters,
        glyph_pool: Arc::clone(&loaded.glyph_pool),
        glyph_specs: glyphs,
        fea_content: features_fea,
    })?;

    Ok(CompiledJob {
        label,
        output_path,
        add_nonhinting_prep: !crate::ir_source::metadata::has_effective_gasp(source),
        is_full_axis,
        ir_source,
    })
}

fn resolve_drop_axes(raw_axes: &[String]) -> Result<Vec<Tag>> {
    raw_axes.iter().map(|s| parse_tag(s.trim())).collect()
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
            on_font(run_single_job(job, t_total)?)?;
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
                    while !cancelled_ref.load(Ordering::Acquire) {
                        let Some(job) = queue_ref.lock().ok().and_then(|mut g| g.next()) else {
                            break;
                        };
                        match run_single_job(job, t_total) {
                            Ok(font) => {
                                if cancelled_ref.load(Ordering::Acquire)
                                    || worker_tx.send(Ok(font)).is_err()
                                {
                                    cancelled_ref.store(true, Ordering::Release);
                                    return;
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
            .filter_map(|handle| handle.join().err())
            .next();

        stream_result?;
        if let Some(payload) = first_panic {
            std::panic::resume_unwind(payload);
        }
        Ok(())
    })
}

fn run_single_job(job: CompiledJob, t_total: &Instant) -> Result<BuiltFont> {
    let CompiledJob {
        label,
        output_path,
        add_nonhinting_prep,
        ir_source,
        ..
    } = job;

    let t_fc = Instant::now();
    let mut bytes = fontc::generate_font(Box::new(ir_source), fontc::Options::default())
        .map_err(|err| Error::Fontc(format!("{}: {err}", output_path.display())))?;
    let fontc_secs = t_fc.elapsed().as_secs_f64();

    let t_post = Instant::now();
    if add_nonhinting_prep {
        let font = FontRef::new(&bytes)
            .map_err(|err| Error::Fontc(format!("{}: {err}", output_path.display())))?;
        bytes = FontBuilder::new()
            .add_raw(Tag::new(b"prep"), &UNHINTED_PREP)
            .copy_missing_tables(font)
            .build();
    }
    let post_secs = t_post.elapsed().as_secs_f64();

    let fname = output_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(&label);
    log_step(
        t_total,
        &label,
        &format!(
            "Built {} ({:.1} MB) — fontc={:.2}s, post={:.3}s",
            fname,
            bytes.len() as f64 / (1024.0 * 1024.0),
            fontc_secs,
            post_secs,
        ),
    );
    Ok(BuiltFont {
        label,
        output_path,
        bytes,
    })
}

fn log_step(t_total: &Instant, tag: &str, message: &str) {
    let secs = t_total.elapsed().as_secs_f64();
    log::info!("[{secs:6.2}s] [{tag}] {message}");
}
