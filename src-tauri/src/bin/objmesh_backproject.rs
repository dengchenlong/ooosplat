//! Example CLI: SAM2 mask back-projection voting + object/background split.
//!
//! Usage:
//!   objmesh_backproject <project_root> <colmap_model_dir> <masks_dir>
//!       [--min-cluster-points N] [--max-distance-ratio R|none]
//!
//! Reads `<project_root>/final.ply` (read-only), votes every splat against
//! the per-frame mask PNGs in `<masks_dir>`, clusters the candidates, filters
//! whole clusters that are too small or too far from the largest one
//! (`ClusterFilterConfig`, issue #15) and writes
//! `<project_root>/derived/instance.mask` plus the published assets
//! `<project_root>/assets/object-01.ply` / `background.ply` and their
//! `assets/manifest.json` entry (issue #11). Prints vote-ratio statistics and
//! the per-cluster decisions for acceptance evidence.
//!
//! The flow itself lives in `reconstruction::object_split` so the Tauri
//! `split_object_background` command (issue #21) runs exactly the same code.

use std::path::PathBuf;

use ooo_splat::reconstruction::assets::sha256_file;
use ooo_splat::reconstruction::backproject::{write_vote_dump, ClusterFilterOutcome};
use ooo_splat::reconstruction::object_split::{
    split_object_and_background, ObjectSplitConfig, ObjectSplitEvent, ObjectSplitInputs,
};

const USAGE: &str = "usage: objmesh_backproject <project_root> <colmap_model_dir> <masks_dir> \
[--min-cluster-points N] [--max-distance-ratio R|none] [--dump-votes PATH]";

fn main() {
    let arguments = parse_arguments();
    let (project_root, model_dir, masks_dir, filter_config) = (
        arguments.project_root,
        arguments.model_dir,
        arguments.masks_dir,
        arguments.filter,
    );
    let dump_votes = arguments.dump_votes;

    let inputs = ObjectSplitInputs {
        project_root: project_root.clone(),
        model_dir: model_dir.clone(),
        masks_dir: masks_dir.clone(),
    };
    let config = ObjectSplitConfig {
        filter: filter_config,
        ..ObjectSplitConfig::default()
    };
    // `final.ply` is read over again for the position stream; hash it before
    // the split so the CLI can prove the source bytes never moved.
    let final_ply = project_root.join("final.ply");
    let final_ply_sha256_before = sha256_file(&final_ply).expect("hash final.ply");

    let mut step = 0_u32;
    let outcome = split_object_and_background(
        &inputs,
        &config,
        || Ok(()),
        |event| match event {
            ObjectSplitEvent::FramesPaired { .. } => {
                step += 1;
                println!("[{step}/4] pairing COLMAP model with masks from {masks_dir:?}");
            }
            ObjectSplitEvent::VotingFrame {
                frame_index,
                frame_count,
                ..
            } => {
                // Per-frame progress is a carrier, not a stage: the stage
                // header is printed once and the same line is redrawn. Bumping
                // `step` here used to print `[2/4]`, `[3/4]`, ... `[153/4]`.
                if is_stage_start(&event) {
                    step += 1;
                    println!("[{step}/4] voting every splat against the per-frame masks");
                }
                print!("\r      frame {}/{}", frame_index + 1, frame_count);
                if frame_index + 1 == frame_count {
                    println!();
                }
            }
            ObjectSplitEvent::VoteFinished {
                splat_count,
                candidate_count,
            } => println!(
                "      splats: {}; candidates: {} ({:.2}%)",
                splat_count,
                candidate_count,
                100.0 * candidate_count as f64 / splat_count as f64
            ),
            ObjectSplitEvent::CollectingPositions => {
                step += 1;
                println!(
                "[{step}/4] collecting positions and clustering candidates (eps={}, min_points={})",
                config.cluster.eps, config.cluster.min_points
            );
            }
            ObjectSplitEvent::ClustersLabeled { cluster_count } => {
                println!("      clusters: {cluster_count}");
            }
            ObjectSplitEvent::Filtering => println!(
                "      filtering clusters (min_cluster_points={}, max_distance_ratio={})",
                config.filter.min_cluster_points,
                config
                    .filter
                    .max_distance_ratio
                    .map_or_else(|| "none".to_string(), |ratio| format!("{ratio}"))
            ),
            ObjectSplitEvent::Filtered(filtered) => print_cluster_report(filtered),
            ObjectSplitEvent::WritingAssets => {
                step += 1;
                println!("[{step}/4] writing instance.mask and splitting assets");
            }
            ObjectSplitEvent::AssetsSplit(info) => {
                println!(
                    "      object-{:02}.ply: {} splats; background.ply: {} splats; sum = {}",
                    info.object_index,
                    info.object.splat_count,
                    info.background.splat_count,
                    info.object.splat_count + info.background.splat_count,
                );
                println!("      manifest: {}", info.manifest_path.display());
            }
        },
    )
    .expect("split object/background");

    println!(
        "      paired frames: {} of {} masks",
        outcome.frame_count, outcome.mask_count
    );
    let final_ply_sha256_after = sha256_file(&final_ply).expect("hash final.ply");
    assert_eq!(
        final_ply_sha256_before, final_ply_sha256_after,
        "final.ply bytes changed during the split"
    );
    assert_eq!(
        outcome.assets.object.splat_count + outcome.assets.background.splat_count,
        outcome.splat_count,
        "split must be exhaustive"
    );
    assert_eq!(
        outcome.object_count, outcome.assets.object.splat_count,
        "instance bitmap and object.ply must agree"
    );

    if let Some(path) = dump_votes {
        write_vote_dump(
            &path,
            &outcome.positions,
            &outcome.vote,
            &outcome.filter.labels,
        )
        .expect("write vote dump");
        println!("      vote dump: {}", path.display());
    }

    let labels = &outcome.filter.labels;
    let mean = |select: &dyn Fn(usize) -> bool| -> (f64, usize) {
        let mut sum = 0.0_f64;
        let mut n = 0_usize;
        for (index, ratio) in outcome.vote.ratios.iter().enumerate() {
            if select(index) {
                sum += *ratio as f64;
                n += 1;
            }
        }
        if n == 0 {
            (0.0, 0)
        } else {
            (sum / n as f64, n)
        }
    };
    let (object_mean, object_n) = mean(&|i| labels[i] != 0);
    let (background_mean, background_n) = mean(&|i| labels[i] == 0);
    let mut histogram = [0_usize; 11];
    for ratio in &outcome.vote.ratios {
        let bucket = (*ratio * 10.0).round().clamp(0.0, 10.0) as usize;
        histogram[bucket] += 1;
    }
    println!("[stats] object points: {object_n} mean vote ratio = {object_mean:.4}");
    println!("[stats] background points: {background_n} mean vote ratio = {background_mean:.4}");
    println!("[stats] vote-ratio histogram (0.0..1.0, step 0.1):");
    for (bucket, count) in histogram.iter().enumerate() {
        println!("  {:.1}: {}", bucket as f64 / 10.0, count);
    }
    println!("OK");
}

/// Parses the three legacy positional arguments plus the optional filter flags
/// (`--min-cluster-points`, `--max-distance-ratio`; `none` disables the gate)
/// and `--dump-votes PATH` for per-splat voting evidence (issue #16), so an
/// existing three-argument invocation keeps working with the defaults.
struct Arguments {
    project_root: PathBuf,
    model_dir: PathBuf,
    masks_dir: PathBuf,
    filter: ooo_splat::reconstruction::backproject::ClusterFilterConfig,
    dump_votes: Option<PathBuf>,
}

fn parse_arguments() -> Arguments {
    let mut positional: Vec<PathBuf> = Vec::new();
    let mut filter = ooo_splat::reconstruction::backproject::ClusterFilterConfig::default();
    let mut dump_votes = None;
    let mut args = std::env::args().skip(1);
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--dump-votes" => {
                let value = args.next().unwrap_or_else(|| fail("missing value"));
                dump_votes = Some(PathBuf::from(value));
            }
            "--min-cluster-points" => {
                let value = args.next().unwrap_or_else(|| fail("missing value"));
                filter.min_cluster_points = value
                    .parse()
                    .unwrap_or_else(|_| fail("--min-cluster-points needs a non-negative integer"));
            }
            "--max-distance-ratio" => {
                let value = args.next().unwrap_or_else(|| fail("missing value"));
                filter.max_distance_ratio =
                    if value.eq_ignore_ascii_case("none") {
                        None
                    } else {
                        Some(value.parse().unwrap_or_else(|_| {
                            fail("--max-distance-ratio needs a number or `none`")
                        }))
                    };
            }
            "--help" | "-h" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            other if other.starts_with("--") => fail(&format!("unknown option {other}")),
            _ => positional.push(PathBuf::from(argument)),
        }
    }
    if positional.len() != 3 {
        fail("expected exactly three positional arguments");
    }
    let masks_dir = positional.pop().expect("checked length");
    let model_dir = positional.pop().expect("checked length");
    let project_root = positional.pop().expect("checked length");
    Arguments {
        project_root,
        model_dir,
        masks_dir,
        filter,
        dump_votes,
    }
}

fn fail(message: &str) -> ! {
    eprintln!("{message}\n{USAGE}");
    std::process::exit(2);
}

/// Prints the cluster size histogram (top 10) before and after filtering plus
/// the dropped cluster/point totals, so an acceptance run is self-documenting.
fn print_cluster_report(filtered: &ClusterFilterOutcome) {
    let total_clusters = filtered.clusters.len();
    let total_points = filtered.kept_points + filtered.dropped_points;
    println!(
        "      clusters: {} -> {} kept; splats {} -> {} kept, {} dropped in {} clusters",
        total_clusters,
        filtered.kept_clusters,
        total_points,
        filtered.kept_points,
        filtered.dropped_points,
        filtered.dropped_clusters
    );
    println!(
        "      scene diagonal (candidate AABB): {:.3}",
        filtered.scene_diagonal
    );
    println!("      cluster size histogram before filter (top 10):");
    for cluster in filtered.clusters.iter().take(10) {
        println!(
            "        label {:>3}: {:>6} splats  dist {:>7.3}  ratio {:>7.4}  {}",
            cluster.label,
            cluster.points,
            cluster.distance_to_main,
            cluster.distance_ratio,
            if cluster.kept { "keep" } else { "drop" }
        );
    }
    let kept: Vec<_> = filtered
        .clusters
        .iter()
        .filter(|cluster| cluster.kept)
        .collect();
    println!(
        "      cluster size histogram after filter (top 10 of {} kept):",
        kept.len()
    );
    for cluster in kept.iter().take(10) {
        println!(
            "        label {:>3}: {:>6} splats  dist {:>7.3}  ratio {:>7.4}",
            cluster.label, cluster.points, cluster.distance_to_main, cluster.distance_ratio
        );
    }
    if let Some(cluster) = filtered
        .clusters
        .iter()
        .filter(|cluster| !cluster.kept)
        .max_by_key(|cluster| cluster.points)
    {
        println!(
            "      largest dropped cluster: label {} with {} splats (dist {:.3}, ratio {:.4})",
            cluster.label, cluster.points, cluster.distance_to_main, cluster.distance_ratio
        );
    }
}

/// Whether an event starts a new `[n/4]` stage rather than carrying per-frame
/// progress. Only the first voting frame opens the voting stage; the rest just
/// redraw the frame counter (issue #21 follow-up: the counter used to be
/// advanced per frame, printing `[2/4]` through `[153/4]`).
fn is_stage_start(event: &ObjectSplitEvent<'_>) -> bool {
    matches!(
        event,
        ObjectSplitEvent::FramesPaired { .. }
            | ObjectSplitEvent::VotingFrame {
                frame_index: 0,
                ..
            }
            | ObjectSplitEvent::CollectingPositions
            | ObjectSplitEvent::WritingAssets
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn voting(frame_index: u64, frame_count: u64) -> ObjectSplitEvent<'static> {
        ObjectSplitEvent::VotingFrame {
            frame_index,
            frame_count,
            frame_name: "frame_000001",
        }
    }

    #[test]
    fn per_frame_voting_events_do_not_advance_the_stage_counter() {
        assert!(is_stage_start(&voting(0, 153)));
        for index in 1..153 {
            assert!(
                !is_stage_start(&voting(index, 153)),
                "frame {index} must not start a stage"
            );
        }
    }

    #[test]
    fn the_four_real_stages_are_counted_once_each() {
        let events = [
            ObjectSplitEvent::FramesPaired {
                frame_count: 153,
                mask_count: 153,
            },
            voting(0, 153),
            ObjectSplitEvent::CollectingPositions,
            ObjectSplitEvent::WritingAssets,
        ];
        let steps: u32 = events.iter().map(|e| u32::from(is_stage_start(e))).sum();
        assert_eq!(steps, 4, "the CLI prints [n/4], so exactly four stages");
    }
}
