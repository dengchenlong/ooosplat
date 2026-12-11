//! B3 object/background split as one reusable operation (issue #21).
//!
//! The CLI (`bin/objmesh_backproject.rs`) and the `split_object_background`
//! Tauri command both drive [`split_object_and_background`]: load the posed
//! frames + masks, back-project-vote every splat, DBSCAN-cluster the
//! candidates, drop junk clusters, write `derived/instance.mask`, and publish
//! `assets/object-01.ply` / `assets/background.ply` (issue #5/#11).
//!
//! `final.ply` is opened read-only on every path; the split only writes
//! derived assets, so re-running it is idempotent (same counts, same bytes for
//! the derived PLYs, and the manifest entry is updated in place rather than
//! appended).

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::error::{Result, SplatError};
use crate::reconstruction::assets::sha256_file;
use crate::reconstruction::backproject::{
    filter_object_clusters, label_object_clusters, load_frame_views, vote_splats_reported,
    write_instance_mask, ClusterConfig, ClusterFilterConfig, ClusterFilterOutcome, FrameView,
    VoteConfig, VoteOutcome,
};
use crate::reconstruction::ply::stream_splat_cores;
use crate::reconstruction::splat_transform::{export_instance_assets, InstanceAssetInfo};

/// COLMAP model directory inside a project.
pub const COLMAP_MODEL_RELATIVE: &str = "work/colmap/sparse/0";
/// Per-frame SAM2 sidecar masks, written by the Segment stage.
pub const MASKS_RELATIVE: &str = "work/masks";
/// The derived instance bitmap the split writes, relative to the project root.
pub const INSTANCE_MASK_RELATIVE: &str = "derived/instance.mask";

/// Split parameters. Defaults are the calibrated P1/P2 values the CLI uses.
#[derive(Debug, Clone, PartialEq)]
pub struct ObjectSplitConfig {
    pub vote: VoteConfig,
    pub cluster: ClusterConfig,
    pub filter: ClusterFilterConfig,
}

impl Default for ObjectSplitConfig {
    fn default() -> Self {
        Self {
            vote: VoteConfig::default(),
            cluster: ClusterConfig {
                eps: 0.1,
                min_points: 10,
            },
            filter: ClusterFilterConfig::default(),
        }
    }
}

/// Where one split reads its inputs from.
#[derive(Debug, Clone)]
pub struct ObjectSplitInputs {
    pub project_root: PathBuf,
    pub model_dir: PathBuf,
    pub masks_dir: PathBuf,
}

impl ObjectSplitInputs {
    /// Uses the standard project layout (`work/colmap/sparse/0`, `work/masks`).
    pub fn from_project_root(project_root: &Path) -> Self {
        Self {
            project_root: project_root.to_path_buf(),
            model_dir: project_root.join(COLMAP_MODEL_RELATIVE),
            masks_dir: project_root.join(MASKS_RELATIVE),
        }
    }
}

/// Progress emitted while a split runs.
///
/// `VotingFrame` is the per-frame heartbeat the ticket asks for: voting streams
/// the whole PLY once per frame, so the caller learns each frame's completion.
#[derive(Debug, Clone, Copy)]
pub enum ObjectSplitEvent<'a> {
    FramesPaired {
        frame_count: usize,
        mask_count: u64,
    },
    VotingFrame {
        frame_index: u64,
        frame_count: u64,
        frame_name: &'a str,
    },
    VoteFinished {
        splat_count: u64,
        candidate_count: u64,
    },
    CollectingPositions,
    ClustersLabeled {
        cluster_count: usize,
    },
    Filtering,
    Filtered(&'a ClusterFilterOutcome),
    WritingAssets,
    AssetsSplit(&'a InstanceAssetInfo),
}

/// Everything a split produced, for the CLI report and the Tauri result.
#[derive(Debug, Clone)]
pub struct ObjectSplitOutcome {
    pub frame_count: usize,
    pub mask_count: u64,
    pub splat_count: u64,
    pub candidate_count: u64,
    pub vote: VoteOutcome,
    pub positions: Vec<[f64; 3]>,
    pub filter: ClusterFilterOutcome,
    pub object_count: u64,
    pub instance_mask_path: PathBuf,
    pub instance_mask_sha256: String,
    pub assets: InstanceAssetInfo,
}

/// Runs the full B3 split against one project.
///
/// Fails with an actionable message when `work/masks/` is empty (the memory
/// entry for this project records that directory going empty): the split
/// cannot vote without per-frame masks, so the caller must run the Segment
/// stage first.
pub fn split_object_and_background(
    inputs: &ObjectSplitInputs,
    config: &ObjectSplitConfig,
    check_cancelled: impl Fn() -> Result<()>,
    mut emit: impl FnMut(ObjectSplitEvent<'_>),
) -> Result<ObjectSplitOutcome> {
    let project_root = inputs.project_root.as_path();
    let final_ply = project_root.join(crate::reconstruction::assets::FINAL_PLY_NAME);
    if !final_ply.is_file() {
        return Err(SplatError::Process(format!(
            "项目缺少 final.ply，无法拆分物体/背景：{}",
            final_ply.display()
        )));
    }
    let mask_count = count_png_masks(&inputs.masks_dir)?;
    if mask_count == 0 {
        return Err(SplatError::Process(format!(
            "逐帧 mask 目录为空，无法拆分物体/背景：{}；请先运行分割（Segment）阶段，生成逐帧 mask 后再拆分",
            inputs.masks_dir.display()
        )));
    }
    if !inputs.model_dir.is_dir() {
        return Err(SplatError::Process(format!(
            "缺少 COLMAP 模型目录，无法拆分物体/背景：{}",
            inputs.model_dir.display()
        )));
    }
    check_cancelled()?;

    let frames = load_frame_views(&inputs.model_dir, &inputs.masks_dir)?;
    emit(ObjectSplitEvent::FramesPaired {
        frame_count: frames.len(),
        mask_count,
    });
    check_cancelled()?;

    let frame_count = frames.len() as u64;
    let mut cancelled = None;
    let mut on_frame = |index: usize, frame: &FrameView| {
        if let Err(error) = check_cancelled() {
            cancelled = Some(error);
            return;
        }
        emit(ObjectSplitEvent::VotingFrame {
            frame_index: index as u64,
            frame_count,
            frame_name: &frame.name,
        });
    };
    let vote = vote_splats_reported(
        &final_ply,
        &frames,
        &config.vote,
        vote_batch_size(),
        &mut on_frame,
    )?;
    if let Some(error) = cancelled {
        return Err(error);
    }
    let candidate_count = vote
        .candidates
        .iter()
        .filter(|candidate| **candidate)
        .count() as u64;
    emit(ObjectSplitEvent::VoteFinished {
        splat_count: vote.splat_count,
        candidate_count,
    });
    check_cancelled()?;

    emit(ObjectSplitEvent::CollectingPositions);
    let mut positions: Vec<[f64; 3]> = Vec::with_capacity(vote.splat_count as usize);
    stream_splat_cores(&final_ply, vote_batch_size(), &mut |batch| {
        positions.extend(batch.iter().map(|splat| splat.position));
        Ok(())
    })?;
    if positions.len() as u64 != vote.splat_count {
        return Err(SplatError::Process(format!(
            "反投影投票的 splat 数量 {} 与位置数量 {} 不一致",
            vote.splat_count,
            positions.len()
        )));
    }
    check_cancelled()?;

    let clusters = label_object_clusters(&positions, &vote.candidates, &config.cluster);
    emit(ObjectSplitEvent::ClustersLabeled {
        cluster_count: clusters.cluster_count,
    });
    check_cancelled()?;

    emit(ObjectSplitEvent::Filtering);
    let filter = filter_object_clusters(&positions, &clusters.labels, &config.filter)?;
    emit(ObjectSplitEvent::Filtered(&filter));
    check_cancelled()?;

    let instance_mask_path = project_root.join(INSTANCE_MASK_RELATIVE);
    let object_count = write_instance_mask(&instance_mask_path, vote.splat_count, &filter.labels)?;
    let instance_mask_sha256 = sha256_file(&instance_mask_path)?;
    check_cancelled()?;

    emit(ObjectSplitEvent::WritingAssets);
    let assets = export_instance_assets(project_root, &check_cancelled)?;
    emit(ObjectSplitEvent::AssetsSplit(&assets));

    if assets.object.splat_count + assets.background.splat_count != vote.splat_count {
        return Err(SplatError::Process(format!(
            "拆分不完整：object {} + background {} != final {}",
            assets.object.splat_count, assets.background.splat_count, vote.splat_count
        )));
    }
    if object_count != assets.object.splat_count {
        return Err(SplatError::Process(format!(
            "instance.mask 物体数 {object_count} 与 object.ply splat 数 {} 不一致",
            assets.object.splat_count
        )));
    }
    Ok(ObjectSplitOutcome {
        frame_count: frames.len(),
        mask_count,
        splat_count: vote.splat_count,
        candidate_count,
        vote,
        positions,
        filter,
        object_count,
        instance_mask_path,
        instance_mask_sha256,
        assets,
    })
}

/// PLY streaming batch size, matching the CLI's historical 4096.
fn vote_batch_size() -> usize {
    4096
}

fn count_png_masks(masks_dir: &Path) -> Result<u64> {
    let entries = match std::fs::read_dir(masks_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error.into()),
    };
    let mut count = 0_u64;
    for entry in entries {
        let path = entry?.path();
        if path.is_file()
            && path
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("png"))
        {
            count += 1;
        }
    }
    Ok(count)
}

/// Progress payload the Tauri command forwards as `gaussian-split-progress`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObjectSplitProgress {
    /// `frames`, `voting`, `clustering`, `filtering`, `writing`, `done`.
    pub stage: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_index: Option<u64>,
    pub frame_count: u64,
    pub progress: f64,
}

impl ObjectSplitProgress {
    pub fn from_event(event: &ObjectSplitEvent<'_>, frame_count: u64) -> Self {
        let (stage, frame_index, progress, frame_count) = match event {
            ObjectSplitEvent::FramesPaired { frame_count, .. } => {
                ("frames", None, 2.0, *frame_count as u64)
            }
            ObjectSplitEvent::VotingFrame {
                frame_index,
                frame_count,
                ..
            } => (
                "voting",
                Some(*frame_index),
                2.0 + 80.0 * (*frame_index + 1) as f64 / (*frame_count).max(1) as f64,
                *frame_count,
            ),
            ObjectSplitEvent::VoteFinished { .. } => ("voting", None, 84.0, frame_count),
            ObjectSplitEvent::CollectingPositions => ("clustering", None, 86.0, frame_count),
            ObjectSplitEvent::ClustersLabeled { .. } => ("clustering", None, 88.0, frame_count),
            ObjectSplitEvent::Filtering => ("filtering", None, 90.0, frame_count),
            ObjectSplitEvent::Filtered(_) => ("filtering", None, 92.0, frame_count),
            ObjectSplitEvent::WritingAssets => ("writing", None, 94.0, frame_count),
            ObjectSplitEvent::AssetsSplit(_) => ("done", None, 100.0, frame_count),
        };
        Self {
            stage,
            frame_index,
            frame_count,
            progress,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reconstruction::assets::sha256_file;
    use std::io::Write;

    const WIDTH: u32 = 64;
    const HEIGHT: u32 = 48;
    const FOCAL: f64 = 800.0;
    /// Object splats sit on a filled ball just in front of the camera.
    const CUBE_HALF: f64 = 0.1;
    const DEPTH: f64 = 5.0;

    fn model_dir(root: &Path) -> PathBuf {
        root.join(COLMAP_MODEL_RELATIVE)
    }

    fn masks_dir(root: &Path) -> PathBuf {
        root.join(MASKS_RELATIVE)
    }

    /// Writes a full Gaussian PLY: 60 object splats on a cube-ish lattice in
    /// front of the camera, 60 background splats on a ring behind/around it.
    fn write_split_scene(root: &Path) -> Vec<[f64; 3]> {
        let mut positions = Vec::new();
        for i in 0..4 {
            for j in 0..4 {
                for k in 0..4 {
                    positions.push([
                        -CUBE_HALF + 2.0 * CUBE_HALF * f64::from(i) / 3.0,
                        -CUBE_HALF + 2.0 * CUBE_HALF * f64::from(j) / 3.0,
                        DEPTH - CUBE_HALF + 2.0 * CUBE_HALF * f64::from(k) / 3.0,
                    ]);
                }
            }
        }
        let object_len = positions.len();
        // Background: a ring at depth ~9, far outside the mask but on-image.
        for i in 0..12 {
            let angle = std::f64::consts::TAU * f64::from(i) / 12.0;
            for depth in [9.0, 10.0] {
                positions.push([1.2 * angle.cos(), 1.2 * angle.sin(), depth]);
            }
        }
        for i in 0..12 {
            let angle = std::f64::consts::TAU * (f64::from(i) + 0.5) / 12.0;
            positions.push([0.9 * angle.cos(), 0.9 * angle.sin(), 20.0]);
        }
        let sh = [
            "f_dc_0", "f_dc_1", "f_dc_2", "opacity", "scale_0", "scale_1", "scale_2", "rot_0",
            "rot_1", "rot_2", "rot_3",
        ];
        let mut bytes = format!(
            "ply\nformat binary_little_endian 1.0\nelement vertex {}\nproperty float x\nproperty float y\nproperty float z\n{}end_header\n",
            positions.len(),
            sh.iter().map(|name| format!("property float {name}\n")).collect::<String>(),
        )
        .into_bytes();
        let scale = 0.01_f64.ln();
        for position in &positions {
            for value in [position[0], position[1], position[2]] {
                bytes.extend_from_slice(&(value as f32).to_le_bytes());
            }
            for value in [
                0.0_f32,
                0.0,
                0.0,
                2.0,
                scale as f32,
                scale as f32,
                scale as f32,
                1.0,
                0.0,
                0.0,
                0.0,
            ] {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
        }
        std::fs::write(root.join("final.ply"), bytes).unwrap();
        let _ = object_len;
        positions
    }

    /// One pinhole camera at the origin looking down +z, identity rotation.
    fn write_model(root: &Path, image_count: usize) {
        let dir = model_dir(root);
        std::fs::create_dir_all(&dir).unwrap();
        let mut cameras = std::fs::File::create(dir.join("cameras.bin")).unwrap();
        cameras.write_all(&1_u64.to_le_bytes()).unwrap();
        cameras.write_all(&1_u32.to_le_bytes()).unwrap();
        cameras.write_all(&1_i32.to_le_bytes()).unwrap();
        cameras.write_all(&u64::from(WIDTH).to_le_bytes()).unwrap();
        cameras.write_all(&u64::from(HEIGHT).to_le_bytes()).unwrap();
        for value in [FOCAL, FOCAL, WIDTH as f64 / 2.0, HEIGHT as f64 / 2.0] {
            cameras.write_all(&value.to_le_bytes()).unwrap();
        }
        let mut images = std::fs::File::create(dir.join("images.bin")).unwrap();
        images
            .write_all(&(image_count as u64).to_le_bytes())
            .unwrap();
        for index in 0..image_count {
            // Slight orbit so the object is not perfectly axis aligned.
            let angle = 0.05 * index as f64;
            let (sin, cos) = angle.sin_cos();
            let quaternion = [1.0_f64, 0.0, 0.0, 0.0];
            images
                .write_all(&((index + 1) as u32).to_le_bytes())
                .unwrap();
            for value in quaternion {
                images.write_all(&value.to_le_bytes()).unwrap();
            }
            // translation moves the camera, cancelling the orbit for the object
            for value in [0.0_f64, 0.0, 0.0] {
                images.write_all(&value.to_le_bytes()).unwrap();
            }
            images.write_all(&1_u32.to_le_bytes()).unwrap();
            let name = format!("frame_{:06}.jpg", index + 1);
            images.write_all(name.as_bytes()).unwrap();
            images.write_all(&[0_u8]).unwrap();
            images.write_all(&0_u64.to_le_bytes()).unwrap();
            let _ = (sin, cos);
        }
    }

    /// Mask is a centred rectangle covering only the object's projection.
    fn write_masks(root: &Path, image_count: usize) {
        let dir = masks_dir(root);
        std::fs::create_dir_all(&dir).unwrap();
        for index in 0..image_count {
            let mut image = image::GrayImage::new(WIDTH, HEIGHT);
            for y in 0..HEIGHT {
                for x in 0..WIDTH {
                    let on = (20..=44).contains(&x) && (14..=34).contains(&y);
                    image.put_pixel(x, y, image::Luma([if on { 255 } else { 0 }]));
                }
            }
            image
                .save(dir.join(format!("frame_{:06}.png", index + 1)))
                .unwrap();
        }
    }

    fn project_with_scene() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        write_split_scene(dir.path());
        write_model(dir.path(), 4);
        write_masks(dir.path(), 4);
        dir
    }

    #[test]
    fn split_succeeds_on_standard_layout_and_balances_object_background() {
        let project = project_with_scene();
        let inputs = ObjectSplitInputs::from_project_root(project.path());
        let outcome =
            split_object_and_background(&inputs, &ObjectSplitConfig::default(), || Ok(()), |_| {})
                .unwrap();

        assert_eq!(outcome.frame_count, 4);
        assert_eq!(outcome.mask_count, 4);
        assert!(outcome.object_count > 0);
        assert_eq!(
            outcome.assets.object.splat_count + outcome.assets.background.splat_count,
            outcome.splat_count
        );
        assert_eq!(outcome.object_count, outcome.assets.object.splat_count);
        assert!(project.path().join("derived/instance.mask").is_file());
        assert!(project.path().join("assets/object-01.ply").is_file());
        assert!(project.path().join("assets/background.ply").is_file());
        assert_eq!(
            outcome.instance_mask_sha256,
            sha256_file(&outcome.instance_mask_path).unwrap()
        );
    }

    #[test]
    fn empty_masks_directory_is_rejected_with_segment_hint() {
        let project = project_with_scene();
        std::fs::remove_dir_all(masks_dir(project.path())).unwrap();
        std::fs::create_dir_all(masks_dir(project.path())).unwrap();
        let inputs = ObjectSplitInputs::from_project_root(project.path());
        let error =
            split_object_and_background(&inputs, &ObjectSplitConfig::default(), || Ok(()), |_| {})
                .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("mask"), "unexpected error: {message}");
        assert!(
            message.contains("分割"),
            "must point at the Segment stage: {message}"
        );
        // Nothing was published.
        assert!(!project.path().join("assets/object-01.ply").exists());
        assert!(!project.path().join("derived/instance.mask").exists());
    }

    #[test]
    fn second_split_is_idempotent_and_never_touches_final_ply() {
        let project = project_with_scene();
        let final_ply = project.path().join("final.ply");
        let before = sha256_file(&final_ply).unwrap();
        let inputs = ObjectSplitInputs::from_project_root(project.path());
        let config = ObjectSplitConfig::default();

        let first = split_object_and_background(&inputs, &config, || Ok(()), |_| {}).unwrap();
        let first_object = sha256_file(&first.assets.object_path).unwrap();
        let first_background = sha256_file(&first.assets.background_path).unwrap();
        let first_mask = first.instance_mask_sha256.clone();

        let second = split_object_and_background(&inputs, &config, || Ok(()), |_| {}).unwrap();

        assert_eq!(first.splat_count, second.splat_count);
        assert_eq!(first.object_count, second.object_count);
        assert_eq!(
            first.assets.object.splat_count, second.assets.object.splat_count,
            "object count must not drift between runs"
        );
        assert_eq!(
            first.assets.background.splat_count, second.assets.background.splat_count,
            "background count must not drift between runs"
        );
        assert_eq!(
            sha256_file(&second.assets.object_path).unwrap(),
            first_object
        );
        assert_eq!(
            sha256_file(&second.assets.background_path).unwrap(),
            first_background
        );
        assert_eq!(second.instance_mask_sha256, first_mask);
        assert_eq!(
            sha256_file(&final_ply).unwrap(),
            before,
            "final.ply must never change"
        );
    }

    #[test]
    fn missing_final_ply_is_reported_before_any_write() {
        let project = project_with_scene();
        std::fs::remove_file(project.path().join("final.ply")).unwrap();
        let inputs = ObjectSplitInputs::from_project_root(project.path());
        let error =
            split_object_and_background(&inputs, &ObjectSplitConfig::default(), || Ok(()), |_| {})
                .unwrap_err();
        assert!(error.to_string().contains("final.ply"));
        assert!(!project.path().join("assets").exists());
    }

    #[test]
    fn cancellation_before_voting_writes_nothing() {
        let project = project_with_scene();
        let inputs = ObjectSplitInputs::from_project_root(project.path());
        let calls = std::cell::Cell::new(0_u32);
        let result = split_object_and_background(
            &inputs,
            &ObjectSplitConfig::default(),
            || {
                calls.set(calls.get() + 1);
                Err(crate::error::SplatError::Cancelled)
            },
            |_| {},
        );
        assert!(matches!(result, Err(crate::error::SplatError::Cancelled)));
        assert!(!project.path().join("derived/instance.mask").exists());
        assert!(calls.get() > 0);
    }

    #[test]
    fn progress_events_cover_every_frame_and_end_at_done() {
        let project = project_with_scene();
        let inputs = ObjectSplitInputs::from_project_root(project.path());
        let mut events = Vec::new();
        let outcome = split_object_and_background(
            &inputs,
            &ObjectSplitConfig::default(),
            || Ok(()),
            |event| record(&mut events, event),
        )
        .unwrap();
        let voting_frames: Vec<u64> = events
            .iter()
            .filter_map(|event| match event {
                TestEvent::VotingFrame { frame_index, .. } => Some(*frame_index),
                _ => None,
            })
            .collect();
        assert_eq!(voting_frames, vec![0, 1, 2, 3]);
        assert!(matches!(events.last(), Some(TestEvent::AssetsSplit(_))));
        assert_eq!(outcome.frame_count, 4);
    }

    #[derive(Debug)]
    enum TestEvent {
        VotingFrame { frame_index: u64 },
        AssetsSplit(()),
    }

    /// Coerces a borrowed event into an owned test record.
    pub(super) fn record(events: &mut Vec<TestEvent>, event: ObjectSplitEvent<'_>) {
        match event {
            ObjectSplitEvent::VotingFrame { frame_index, .. } => {
                events.push(TestEvent::VotingFrame { frame_index })
            }
            ObjectSplitEvent::AssetsSplit(_) => events.push(TestEvent::AssetsSplit(())),
            _ => {}
        }
    }
}
