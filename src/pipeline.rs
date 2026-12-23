//! Pure in-memory multi-target variable icon font compiler pipeline.

use crate::codepoints::CodepointMap;
use crate::compiler::BuiltFont;
use crate::error::{Error, Result};
use crate::ir_source::{IconSource, SharedSource};
use crate::manifest::Manifest;
use crate::masters::DesignSpace;
use crate::outline::{CurveMode, Outline, has_ignored_parts};
use crate::target::TargetPlan;
use fontdrasil::types::Tag;
use glyphs_reader::Font;
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;
use write_fonts::FontBuilder;
use write_fonts::read::FontRef;

/// `PUSHW 511, SCANCTRL, PUSHB 4, SCANTYPE`: keeps thin strokes from breaking up at small sizes.
/// Same as `gftools fix-nonhinting`.
const UNHINTED_PREP: [u8; 7] = [0xB8, 0x01, 0xFF, 0x85, 0xB0, 0x04, 0x8D];

struct CompiledJob {
    label: String,
    output_path: PathBuf,
    add_nonhinting_prep: bool,
    is_full_axis: bool,
    ir_source: IconSource,
}

/// Compiles all targets in `manifest` from `source` purely in memory, invoking `on_font` **on the
/// calling thread** as soon as each font finishes compiling so buffers can be streamed immediately
/// without holding every compiled `.ttf` in memory at once.
#[allow(clippy::too_many_arguments)]
pub(crate) fn compile_plan_streaming<F>(
    mut source: Font,
    manifest: &Manifest,
    codepoints: &CodepointMap,
    output_dir: Option<&Path>,
    parallel_fonts: usize,
    curve_mode: CurveMode,
    on_font: F,
) -> Result<()>
where
    F: FnMut(BuiltFont) -> Result<()>,
{
    let t_total = Instant::now();
    if manifest.targets.is_empty() {
        return Ok(());
    }

    let space = DesignSpace::new(&source, manifest)?;
    source.default_master_idx = space.default_master;
    let plans: Vec<_> = manifest
        .targets
        .values()
        .map(|target| TargetPlan::new(&source, &space, manifest, target, codepoints))
        .collect();
    let drawings: HashSet<usize> = plans
        .iter()
        .flat_map(|plan| plan.glyphs.values().map(|glyph| glyph.source))
        .collect();

    let t_pool = Instant::now();
    let mut ignored: Vec<&str> = drawings
        .iter()
        .map(|&i| &source.glyphs[&source.glyph_order[i]])
        .filter(|glyph| has_ignored_parts(glyph))
        .map(|glyph| glyph.name.as_str())
        .collect();
    if !ignored.is_empty() {
        ignored.sort_unstable();
        log::warn!("open paths and alternate layers are left out: {ignored:?}");
    }
    let outlines = drawings
        .into_par_iter()
        .map(|i| {
            let glyph = &source.glyphs[&source.glyph_order[i]];
            Ok((i, Outline::read(&source, glyph, curve_mode)?))
        })
        .collect::<Result<HashMap<_, _>>>()?;
    let num_authored = source.masters.len();
    let num_derived = space.masters.len() - num_authored;
    let glyphs_processed = outlines.len();
    let total_glyphs = source.glyph_order.len();
    // Source glyphs take up a lot of memory, which `fontc` needs.
    source.glyphs.clear();
    let shared = Arc::new(SharedSource {
        font: source,
        space,
        outlines,
    });
    log_step(
        &t_total,
        "POOL",
        &format!(
            "Loaded {} masters + {} derived masters across {}/{} glyphs in {:.2}s",
            num_authored,
            num_derived,
            glyphs_processed,
            total_glyphs,
            t_pool.elapsed().as_secs_f64(),
        ),
    );

    let t_prep = Instant::now();
    let jobs: Vec<CompiledJob> = manifest
        .targets
        .iter()
        .zip(plans)
        .map(|((label, target), plan)| {
            let output_path = join_output_path(output_dir, &target.output);
            let is_full_axis = target.drop_axes.is_empty();
            let ir_source = IconSource::new(Arc::clone(&shared), manifest, target, plan)
                .map_err(|err| Error::Fontc(format!("{}: {err}", output_path.display())))?;
            Ok(CompiledJob {
                label: label.clone(),
                output_path,
                add_nonhinting_prep: ir_source.is_unhinted(),
                is_full_axis,
                ir_source,
            })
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
    drop(shared);

    execute_jobs_streaming(parallel_fonts, jobs, &t_total, on_font)
}

fn join_output_path(output_dir: Option<&Path>, rel: &Path) -> PathBuf {
    match output_dir {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join(rel),
        _ => rel.to_path_buf(),
    }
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
