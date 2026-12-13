//! `objmesh_dual` — route-A dual training from the command line (issue #9).
//!
//! Trains the object and background datasets assembled by `objmesh_datasets`,
//! one after the other, and leaves the object and background PLYs in their own
//! output directories. The pipeline UI will call `pipeline::brush_dual` directly;
//! this binary exists so the same orchestration can be exercised and accepted
//! without the app, and so a failed long run can be reproduced in one command.
//!
//! ```text
//! objmesh_dual --engines <dir containing brush/> --out <dir> \
//!     [--object-dir NAME] [--background-dir NAME] \
//!     [--steps N] [--max-resolution N] [--invert-masks] \
//!     [--alpha-mode masked|transparent] \
//!     <dataset-object> <dataset-background>
//! ```
//!
//! This binary trains already-assembled datasets; `--no-cull-points` lives on
//! `objmesh_datasets` (which does the assembly) and on `splatstudio dual-train`
//! (which runs the pipeline end to end).

use std::path::PathBuf;

use ooo_splat::engines::brush::{self, BrushGpuLaunchPolicy, BrushTrainingOptions};
use ooo_splat::engines::health::{check_colmap_acceleration, EnginePaths};
use ooo_splat::pipeline::brush_dual::{plan_dual_training, run_dual_training, verify_dual_outputs};
use ooo_splat::presets::quality::BrushTrainingPreset;

const USAGE: &str = "usage: objmesh_dual --engines <dir> --out <dir> [--object-dir NAME] \
[--background-dir NAME] [--steps N] [--max-resolution N] [--invert-masks] \
[--alpha-mode masked|transparent] \
<dataset-object> <dataset-background>";

struct Options {
    engines: PathBuf,
    out: PathBuf,
    object_dir: String,
    background_dir: String,
    steps: usize,
    max_resolution: u32,
    invert_masks: bool,
    alpha_mode: Option<&'static str>,
    datasets: Vec<PathBuf>,
}

fn usage() -> ! {
    eprintln!("{USAGE}");
    std::process::exit(2);
}

fn parse() -> Options {
    parse_from(std::env::args().skip(1)).unwrap_or_else(|| usage())
}

/// Parses the argument vector without touching the process environment so the
/// flag handling (notably `--alpha-mode`) is covered by unit tests rather than
/// only by a multi-minute training run.
///
/// Returns `None` for anything malformed; the caller turns that into `usage()`.
fn parse_from<I: IntoIterator<Item = String>>(args: I) -> Option<Options> {
    let mut args = args.into_iter();
    let mut engines = None;
    let mut out = None;
    let mut object_dir = "dataset-object".to_string();
    let mut background_dir = "dataset-background".to_string();
    let mut steps = 300_usize;
    let mut max_resolution = 480_u32;
    let mut invert_masks = false;
    let mut alpha_mode = None;
    let mut datasets = Vec::new();
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--engines" => engines = args.next().map(PathBuf::from),
            "--out" => out = args.next().map(PathBuf::from),
            "--object-dir" => object_dir = args.next()?,
            "--background-dir" => background_dir = args.next()?,
            "--steps" => steps = args.next()?.parse().ok()?,
            "--max-resolution" => max_resolution = args.next()?.parse().ok()?,
            "--invert-masks" => invert_masks = true,
            "--alpha-mode" => alpha_mode = Some(parse_alpha_mode(&args.next()?)?),
            other if other.starts_with("--") => return None,
            other => datasets.push(PathBuf::from(other)),
        }
    }
    if datasets.len() != 2 {
        return None;
    }
    Some(Options {
        engines: engines?,
        out: out?,
        object_dir,
        background_dir,
        steps,
        max_resolution,
        invert_masks,
        alpha_mode,
        datasets,
    })
}

/// Narrows the CLI spelling to the two values Brush accepts. Brush treats an
/// unknown value as an error deep inside its own argument parser, so the failure
/// would otherwise surface minutes into a run.
fn parse_alpha_mode(value: &str) -> Option<&'static str> {
    match value {
        "masked" => Some("masked"),
        "transparent" => Some("transparent"),
        _ => None,
    }
}

#[tokio::main]
async fn main() {
    std::process::exit(run(parse()).await);
}

async fn run(options: Options) -> i32 {
    let paths = EnginePaths::from_root(&options.engines);
    if let Err(error) = brush::require_verified_cli(&paths.brush) {
        eprintln!(
            "错误：Brush 可执行文件不可用（{}）：{error}",
            paths.brush.display()
        );
        return 1;
    }
    let jobs = match plan_dual_training(
        &options.datasets,
        &options.out,
        &options.object_dir,
        &options.background_dir,
    ) {
        Ok(jobs) => jobs,
        Err(error) => {
            eprintln!("错误：{error}");
            return 1;
        }
    };
    for job in &jobs {
        println!(
            "plan: {} <- {} -> {} / {}",
            job.polarity.label(),
            job.dataset.display(),
            job.output_directory.display(),
            job.export_name
        );
    }

    let preset = BrushTrainingPreset {
        total_steps: options.steps,
        max_resolution: options.max_resolution,
        refine_every: 200,
        max_splats: None,
        densification: None,
    };
    let acceleration = check_colmap_acceleration(&paths).await;
    let policy = BrushGpuLaunchPolicy::from_acceleration(&acceleration);
    println!("brush: {}", paths.brush.display());
    let manager = ooo_splat::process::ProcessManager::new();
    let invert_masks = options.invert_masks;
    let alpha_mode = options.alpha_mode;

    let outcome = run_dual_training(&jobs, |job| {
        let started = std::time::Instant::now();
        println!(
            "train: {} <- {}",
            job.polarity.label(),
            job.dataset.display()
        );
        let policy = &policy;
        let brush_bin = &paths.brush;
        let manager = &manager;
        async move {
            let result = brush::train(
                brush_bin,
                &job.dataset,
                &job.output_directory,
                BrushTrainingOptions {
                    alpha_mode,
                    warm: None,
                    preset,
                    panorama: false,
                    log_path: job.output_directory.join("brush.log"),
                    gpu_launch_policy: policy,
                    export_name: &job.export_name,
                    invert_masks,
                },
                manager,
                None,
            )
            .await;
            match result {
                Ok(path) => {
                    println!(
                        "done: {} in {:.1}s -> {}",
                        job.polarity.label(),
                        started.elapsed().as_secs_f64(),
                        path.display()
                    );
                    Ok(path)
                }
                Err(error) => Err(error),
            }
        }
    })
    .await;

    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            eprintln!("错误：{error}");
            return 1;
        }
    };
    if let Err(error) = verify_dual_outputs(&outcome) {
        eprintln!("错误：{error}");
        return 1;
    }
    println!(
        "ok: object={} background={}",
        outcome.object.display(),
        outcome.background.display()
    );
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_args(extra: &[&str]) -> Option<Options> {
        let mut args = vec![
            "--engines".to_string(),
            "engines".to_string(),
            "--out".to_string(),
            "out".to_string(),
        ];
        args.extend(extra.iter().map(|value| value.to_string()));
        args.extend([
            "dataset-object".to_string(),
            "dataset-background".to_string(),
        ]);
        parse_from(args)
    }

    #[test]
    fn alpha_mode_defaults_to_none_so_plain_runs_are_byte_identical() {
        let options = parse_args(&[]).expect("plain arguments parse");
        assert_eq!(options.alpha_mode, None);
        assert!(!options.invert_masks);
    }

    #[test]
    fn alpha_mode_transparent_reaches_the_options() {
        let options = parse_args(&["--alpha-mode", "transparent"]).expect("alpha-mode parses");
        assert_eq!(options.alpha_mode, Some("transparent"));
    }

    #[test]
    fn alpha_mode_masked_is_accepted() {
        let options = parse_args(&["--alpha-mode", "masked"]).expect("alpha-mode parses");
        assert_eq!(options.alpha_mode, Some("masked"));
    }

    #[test]
    fn unknown_alpha_mode_is_rejected_rather_than_passed_to_brush() {
        // Brush would only fail minutes into a run; rejecting here keeps the
        // failure immediate and attributable.
        assert!(parse_args(&["--alpha-mode", "opaque"]).is_none());
        assert!(parse_args(&["--alpha-mode"]).is_none());
    }

    #[test]
    fn alpha_mode_combines_with_invert_masks() {
        let options =
            parse_args(&["--invert-masks", "--alpha-mode", "transparent"]).expect("flags combine");
        assert!(options.invert_masks);
        assert_eq!(options.alpha_mode, Some("transparent"));
    }

    #[test]
    fn missing_required_flags_or_datasets_fail_to_parse() {
        assert!(parse_from(Vec::<String>::new()).is_none());
        let one_dataset = vec![
            "--engines".to_string(),
            "engines".to_string(),
            "--out".to_string(),
            "out".to_string(),
            "dataset-object".to_string(),
        ];
        assert!(parse_from(one_dataset).is_none());
        let unknown_flag = parse_args(&["--nope"]);
        assert!(unknown_flag.is_none());
    }
}
