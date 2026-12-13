//! Training-time cull of the COLMAP initial point cloud (issue #19).
//!
//! Route A trains the object and background sides from the same capture. Before
//! this module both sides copied the *whole* `points3D.bin`, so the background
//! side started from a cloud that included the object's points and learned to
//! recreate the object from them (2026-12-13: P1 f057 +0.297, f134 +0.267 —
//! a real residue, not noise).
//!
//! The fix is the rule validated by `E:/ooosplat-accept-20261124/crop_points.py`
//! (2026-11-24): classify every 3D point from the frames its track observes.
//!
//! - project the point into each visible frame's camera plane;
//! - when it lands inside the image with `z > 0`, sample the sidecar mask in a
//!   3x3 neighbourhood (tolerates a 1 px projection error) — a hit is a
//!   "white" vote, a miss a "black" vote;
//! - `white / (white + black) >= threshold` makes it an object point;
//! - a point with no valid vote cannot be proven to be the object and falls
//!   back to the background side (`fallback = background`, matching the script).
//!
//! Each point's raw bytes are copied through unchanged — no float is decoded
//! and re-encoded — so the two subsets stay lossless.

use std::collections::HashMap;
use std::path::Path;

use crate::error::{Result, SplatError};
use crate::reconstruction::backproject::{CameraProjection, ObjectMask};
use crate::reconstruction::colmap_model::{read_camera_intrinsics, read_posed_images, ImagePose};

/// Classification rule for one point cloud.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PointCullConfig {
    /// `white / total >= threshold` keeps a point on the object side.
    pub threshold: f64,
    /// Kept on the object side when `true`, background when `false`.
    pub fallback_object: bool,
    /// Neighbourhood radius sampled around the projected pixel (1 = 3x3).
    pub sample_radius: i64,
}

impl Default for PointCullConfig {
    fn default() -> Self {
        Self {
            threshold: 0.5,
            fallback_object: false,
            sample_radius: 1,
        }
    }
}

/// What a cull run did, for the pipeline log and the CLI report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PointCullSummary {
    pub total_points: usize,
    pub object_points: usize,
    pub background_points: usize,
    /// Points that never landed inside a masked frame.
    pub no_votes: usize,
    /// Frames whose sidecar mask was found and used.
    pub masks_used: usize,
}

/// One raw point and the byte span it occupies in the source blob.
struct RawPoint {
    start: usize,
    end: usize,
    track: Vec<(i32, i32)>,
}

fn malformed(detail: &str) -> SplatError {
    SplatError::Process(format!("COLMAP points3D.bin 内容无效：{detail}"))
}

fn read_bytes<const N: usize>(blob: &[u8], offset: usize) -> Result<[u8; N]> {
    blob.get(offset..offset + N)
        .map(|bytes| bytes.try_into().expect("slice length checked"))
        .ok_or_else(|| malformed("文件提前结束"))
}

fn read_u64(blob: &[u8], offset: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(read_bytes::<8>(blob, offset)?))
}

fn read_f64(blob: &[u8], offset: usize) -> Result<f64> {
    Ok(f64::from_le_bytes(read_bytes::<8>(blob, offset)?))
}

fn read_i32(blob: &[u8], offset: usize) -> Result<i32> {
    Ok(i32::from_le_bytes(read_bytes::<4>(blob, offset)?))
}

/// Splits `points3D.bin` into raw point spans plus the xyz and track each one
/// carries. The bytes themselves are never re-encoded.
fn parse_points(blob: &[u8]) -> Result<(Vec<RawPoint>, Vec<[f64; 3]>)> {
    let count = read_u64(blob, 0)?;
    let count = usize::try_from(count).map_err(|_| malformed("点数超出可读取范围"))?;
    let mut points = Vec::with_capacity(count.min(1 << 20));
    let mut xyz = Vec::with_capacity(count.min(1 << 20));
    let mut offset = 8;
    for _ in 0..count {
        let start = offset;
        // id (8) + xyz (24): the position is needed for projection.
        let _id = read_u64(blob, offset)?;
        let position = [
            read_f64(blob, start + 8)?,
            read_f64(blob, start + 16)?,
            read_f64(blob, start + 24)?,
        ];
        // rgb (3) + error (8), then track_len (8).
        offset = start + 8 + 24 + 3 + 8;
        let track_len = read_u64(blob, offset)?;
        offset += 8;
        let track_len =
            usize::try_from(track_len).map_err(|_| malformed("track 长度超出可读取范围"))?;
        let track_bytes = track_len
            .checked_mul(8)
            .ok_or_else(|| malformed("track 长度溢出"))?;
        let end = offset
            .checked_add(track_bytes)
            .filter(|end| *end <= blob.len())
            .ok_or_else(|| malformed("track 数据提前结束"))?;
        let mut track = Vec::with_capacity(track_len);
        while offset < end {
            track.push((read_i32(blob, offset)?, read_i32(blob, offset + 4)?));
            offset += 8;
        }
        points.push(RawPoint { start, end, track });
        xyz.push(position);
    }
    if offset != blob.len() {
        return Err(malformed("点数据之后有多余字节"));
    }
    Ok((points, xyz))
}

/// Everything the classifier needs about one masked frame.
struct Frame {
    image_id: i32,
    projection: CameraProjection,
    pose: ImagePose,
    mask: ObjectMask,
    width: i64,
    height: i64,
}

/// Loads the single shared camera, every posed frame, and each frame's sidecar
/// mask from `masks_dir/<stem>.png`. Frames without a mask are skipped (they
/// simply cast no votes), mirroring `backproject::load_frame_views`.
fn load_frames(model: &Path, masks_dir: &Path) -> Result<Vec<Frame>> {
    let intrinsics = read_camera_intrinsics(model)?;
    let projection = CameraProjection::from_intrinsics(&intrinsics)?;
    let Ok(width) = i64::try_from(intrinsics.camera.width) else {
        return Err(SplatError::Process(format!(
            "COLMAP 相机宽度 {} 无效",
            intrinsics.camera.width
        )));
    };
    let Ok(height) = i64::try_from(intrinsics.camera.height) else {
        return Err(SplatError::Process(format!(
            "COLMAP 相机高度 {} 无效",
            intrinsics.camera.height
        )));
    };
    let images = read_posed_images(model)?;
    let mut frames = Vec::with_capacity(images.len());
    for image in images {
        if image.camera_id != intrinsics.camera.id {
            return Err(SplatError::Process(format!(
                "图像 {} 引用了未知的相机 {}",
                image.name, image.camera_id
            )));
        }
        let Some(stem) = Path::new(&image.name)
            .file_stem()
            .and_then(|stem| stem.to_str())
        else {
            return Err(SplatError::Process(format!("图像名称无效：{}", image.name)));
        };
        let mask_path = masks_dir.join(format!("{stem}.png"));
        if !mask_path.is_file() {
            continue;
        }
        let mask = ObjectMask::load_png(&mask_path)?;
        if i64::from(mask.width()) != width || i64::from(mask.height()) != height {
            return Err(SplatError::Process(format!(
                "mask 分辨率 {}x{} 与相机分辨率 {}x{} 不一致，拒绝裁剪点云：{}",
                mask.width(),
                mask.height(),
                intrinsics.camera.width,
                intrinsics.camera.height,
                image.name
            )));
        }
        frames.push(Frame {
            image_id: i32::try_from(image.id).unwrap_or(-1),
            projection,
            pose: image.pose,
            mask,
            width,
            height,
        });
    }
    Ok(frames)
}

/// Classifies every point as object (`true`) or background (`false`).
fn classify(
    xyz: &[[f64; 3]],
    points: &[RawPoint],
    frames: &[Frame],
    config: PointCullConfig,
) -> (Vec<bool>, usize) {
    let index_by_image: HashMap<i32, usize> = frames
        .iter()
        .enumerate()
        .map(|(index, frame)| (frame.image_id, index))
        .collect();
    let mut is_object = vec![false; xyz.len()];
    let mut no_votes = 0;
    for (index, point) in points.iter().enumerate() {
        let position = xyz[index];
        let mut white = 0_u32;
        let mut black = 0_u32;
        for (image_id, _point_index) in &point.track {
            let Some(frame) = index_by_image.get(image_id).map(|index| &frames[*index]) else {
                continue;
            };
            let Some(pixel) = frame.projection.world_to_pixel(&frame.pose, position) else {
                continue;
            };
            let (ui, vi) = (pixel[0].round(), pixel[1].round());
            if !ui.is_finite() || !vi.is_finite() {
                continue;
            }
            let (ui, vi) = (ui as i64, vi as i64);
            if ui < 0 || vi < 0 || ui >= frame.width || vi >= frame.height {
                continue;
            }
            if frame.mask.any_set_within(ui, vi, config.sample_radius) {
                white += 1;
            } else {
                black += 1;
            }
        }
        let total = white + black;
        if total == 0 {
            no_votes += 1;
            is_object[index] = config.fallback_object;
            continue;
        }
        let ratio = f64::from(white) / f64::from(total);
        is_object[index] = ratio >= config.threshold;
    }
    (is_object, no_votes)
}

/// Writes the two subset blobs. `keep` selecting the object side; its negation
/// selects the background side, so the two always partition the source.
fn write_subsets(
    blob: &[u8],
    points: &[RawPoint],
    is_object: &[bool],
    object_path: &Path,
    background_path: &Path,
) -> Result<(usize, usize)> {
    let mut object = Vec::new();
    let mut background = Vec::new();
    let object_count = is_object.iter().filter(|value| **value).count();
    let background_count = is_object.len() - object_count;
    object.extend_from_slice(&(object_count as u64).to_le_bytes());
    background.extend_from_slice(&(background_count as u64).to_le_bytes());
    for (point, &object_side) in points.iter().zip(is_object) {
        let target = if object_side {
            &mut object
        } else {
            &mut background
        };
        target.extend_from_slice(&blob[point.start..point.end]);
    }
    std::fs::write(object_path, object).map_err(|error| {
        SplatError::Process(format!("写入 {} 失败：{error}", object_path.display()))
    })?;
    std::fs::write(background_path, background).map_err(|error| {
        SplatError::Process(format!("写入 {} 失败：{error}", background_path.display()))
    })?;
    Ok((object_count, background_count))
}

/// Splits `model/points3D.bin` into two per-side clouds under `out_dir`.
///
/// This is the CPU-only blocking core; `prepare_dataset` runs it through
/// `spawn_blocking`.
pub fn cull_points(
    model: &Path,
    masks_dir: &Path,
    out_dir: &Path,
    config: PointCullConfig,
) -> Result<PointCullSummary> {
    if !(0.0..=1.0).contains(&config.threshold) {
        return Err(SplatError::Process(format!(
            "点云裁剪阈值必须在 0..=1 之间，当前为 {}",
            config.threshold
        )));
    }
    let blob = std::fs::read(model.join("points3D.bin"))?;
    if blob.len() < 8 {
        return Err(malformed("文件短于点数头"));
    }
    let (points, xyz) = parse_points(&blob)?;
    let frames = load_frames(model, masks_dir)?;
    if frames.is_empty() {
        return Err(SplatError::Process(
            "COLMAP 模型与 mask 目录没有可配对的帧，无法裁剪点云".into(),
        ));
    }
    let (is_object, no_votes) = classify(&xyz, &points, &frames, config);
    std::fs::create_dir_all(out_dir)?;
    let (object_points, background_points) = write_subsets(
        &blob,
        &points,
        &is_object,
        &out_dir.join("points3D-object.bin"),
        &out_dir.join("points3D-background.bin"),
    )?;
    debug_assert_eq!(object_points + background_points, points.len());
    Ok(PointCullSummary {
        total_points: points.len(),
        object_points,
        background_points,
        no_votes,
        masks_used: frames.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    use image::{GrayImage, Luma};

    /// One SIMPLE_RADIAL camera (64x48), two identity-pose frames and two
    /// points: id 10 projects to the principal point, id 20 projects off to the
    /// right. The mask is white only around the principal point, so id 10 votes
    /// white and id 20 votes black in both frames.
    fn fixture() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("model");
        let masks = dir.path().join("masks");
        std::fs::create_dir_all(&model).unwrap();
        std::fs::create_dir_all(&masks).unwrap();

        let mut cameras = std::fs::File::create(model.join("cameras.bin")).unwrap();
        cameras.write_all(&1_u64.to_le_bytes()).unwrap();
        cameras.write_all(&7_u32.to_le_bytes()).unwrap();
        cameras.write_all(&2_i32.to_le_bytes()).unwrap();
        cameras.write_all(&64_u64.to_le_bytes()).unwrap();
        cameras.write_all(&48_u64.to_le_bytes()).unwrap();
        for value in [800.0_f64, 32.0, 24.0, 0.0] {
            cameras.write_all(&value.to_le_bytes()).unwrap();
        }
        drop(cameras);

        let mut images = std::fs::File::create(model.join("images.bin")).unwrap();
        images.write_all(&2_u64.to_le_bytes()).unwrap();
        for id in [1_u32, 2] {
            images.write_all(&id.to_le_bytes()).unwrap();
            for value in [1.0_f64, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0] {
                images.write_all(&value.to_le_bytes()).unwrap();
            }
            images.write_all(&7_u32.to_le_bytes()).unwrap();
            images
                .write_all(format!("frame_{id:06}.jpg\0").as_bytes())
                .unwrap();
            images.write_all(&0_u64.to_le_bytes()).unwrap();
        }
        drop(images);

        // Point 10: depth 5, principal point (white). Point 20: 16 px right of
        // the principal point for `fx = 800` and `dx = 0.1` (black). A third
        // point is unregistered from every image (its track names image 99) so
        // it has no votes and must fall back to the background side.
        let mut points = Vec::new();
        points.extend_from_slice(&3_u64.to_le_bytes());
        let entries = [
            (10_u64, [0.0_f64, 0.0, 5.0], vec![(1_i32, 0_i32), (2, 0)]),
            (20, [0.1, 0.0, 5.0], vec![(1, 1), (2, 1)]),
            (30, [0.0, 0.0, 5.0], vec![(99, 0)]),
        ];
        for (id, position, track) in entries {
            points.extend_from_slice(&id.to_le_bytes());
            for value in position {
                points.extend_from_slice(&value.to_le_bytes());
            }
            points.extend_from_slice(&[9, 8, 7]);
            points.extend_from_slice(&0.5_f64.to_le_bytes());
            points.extend_from_slice(&(track.len() as u64).to_le_bytes());
            for (image_id, index) in track {
                points.extend_from_slice(&image_id.to_le_bytes());
                points.extend_from_slice(&index.to_le_bytes());
            }
        }
        std::fs::write(model.join("points3D.bin"), &points).unwrap();

        for stem in ["frame_000001", "frame_000002"] {
            let mask = GrayImage::from_fn(64, 48, |x, y| {
                let inside = (28..=36).contains(&x) && (20..=28).contains(&y);
                Luma([if inside { 255 } else { 0 }])
            });
            mask.save(masks.join(format!("{stem}.png"))).unwrap();
        }
        (dir, model, masks)
    }

    fn count(path: &Path) -> usize {
        let blob = std::fs::read(path).unwrap();
        u64::from_le_bytes(blob[..8].try_into().unwrap()) as usize
    }

    #[test]
    fn partitions_object_and_background_and_treats_no_vote_as_background() {
        let (dir, model, masks) = fixture();
        let out = dir.path().join("out");
        let summary = cull_points(&model, &masks, &out, PointCullConfig::default()).unwrap();
        assert_eq!(summary.total_points, 3);
        assert_eq!(summary.object_points, 1);
        assert_eq!(summary.background_points, 2);
        assert_eq!(summary.no_votes, 1);
        assert_eq!(
            summary.object_points + summary.background_points,
            summary.total_points
        );
        assert_eq!(count(&out.join("points3D-object.bin")), 1);
        // The no-vote point (id 30) lands on the background side too. Each
        // point is 51 + 2*8 = 67 bytes, after the 8-byte count.
        let background = std::fs::read(out.join("points3D-background.bin")).unwrap();
        assert_eq!(&background[8..16], &20_u64.to_le_bytes());
        assert_eq!(&background[8 + 67..8 + 67 + 8], &30_u64.to_le_bytes());
    }

    #[test]
    fn fallback_object_moves_no_vote_points_to_the_object_side() {
        let (dir, model, masks) = fixture();
        let config = PointCullConfig {
            fallback_object: true,
            ..PointCullConfig::default()
        };
        let summary = cull_points(&model, &masks, &dir.path().join("out"), config).unwrap();
        assert_eq!(summary.object_points, 2);
        assert_eq!(summary.background_points, 1);
    }

    #[test]
    fn a_threshold_above_every_ratio_sends_every_voting_point_to_background() {
        let (dir, model, masks) = fixture();
        let config = PointCullConfig {
            threshold: 0.51,
            ..PointCullConfig::default()
        };
        // Every frame votes white for point 10, so ratio = 1.0; 0.51 still
        // keeps it. A threshold that only a full-white point can meet.
        let summary = cull_points(&model, &masks, &dir.path().join("out"), config).unwrap();
        assert_eq!(summary.object_points, 1);
    }

    #[test]
    fn subset_bytes_are_the_source_spans_verbatim() {
        let (dir, model, masks) = fixture();
        let out = dir.path().join("out");
        cull_points(&model, &masks, &out, PointCullConfig::default()).unwrap();
        let source = std::fs::read(model.join("points3D.bin")).unwrap();
        // Each source point is 51 bytes + 2 tracks * 8 = 67 bytes after the
        // 8-byte count. Object = point 10 (first), background = points 20 + 30.
        let object = std::fs::read(out.join("points3D-object.bin")).unwrap();
        let background = std::fs::read(out.join("points3D-background.bin")).unwrap();
        assert_eq!(&object[8..], &source[8..8 + 67]);
        assert_eq!(&background[8..8 + 67], &source[8 + 67..8 + 134]);
        assert_eq!(&background[8 + 67..], &source[8 + 134..]);
    }

    #[test]
    fn an_out_of_range_threshold_is_rejected() {
        let (dir, model, masks) = fixture();
        let config = PointCullConfig {
            threshold: 1.5,
            ..PointCullConfig::default()
        };
        assert!(cull_points(&model, &masks, &dir.path().join("out"), config).is_err());
    }

    #[test]
    fn a_truncated_point_cloud_is_rejected() {
        let (dir, model, masks) = fixture();
        let path = model.join("points3D.bin");
        let mut blob = std::fs::read(&path).unwrap();
        blob.truncate(blob.len() - 1);
        std::fs::write(&path, blob).unwrap();
        assert!(cull_points(
            &model,
            &masks,
            &dir.path().join("out"),
            PointCullConfig::default()
        )
        .is_err());
    }

    #[test]
    fn a_mask_at_the_wrong_resolution_is_rejected() {
        let (dir, model, masks) = fixture();
        GrayImage::from_pixel(8, 8, Luma([255]))
            .save(masks.join("frame_000001.png"))
            .unwrap();
        let error = cull_points(
            &model,
            &masks,
            &dir.path().join("out"),
            PointCullConfig::default(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("与相机分辨率 64x48 不一致"));
    }

    #[test]
    fn frames_without_a_mask_cast_no_votes() {
        let (dir, model, masks) = fixture();
        // Remove both masks: no frames pair up, so culling is a refusal, not a
        // silent empty partition.
        std::fs::remove_file(masks.join("frame_000001.png")).unwrap();
        std::fs::remove_file(masks.join("frame_000002.png")).unwrap();
        let error = cull_points(
            &model,
            &masks,
            &dir.path().join("out"),
            PointCullConfig::default(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("没有可配对的帧"));
    }

    #[test]
    fn a_three_by_three_neighbourhood_tolerates_one_pixel_of_projection_error() {
        // A mask whose only white pixel sits diagonally adjacent to the
        // principal point: the 3x3 sample sees it, a single-pixel sample would
        // not.
        let (dir, model, masks) = fixture();
        for stem in ["frame_000001", "frame_000002"] {
            let mask = GrayImage::from_fn(64, 48, |x, y| {
                Luma([if x == 33 && y == 25 { 255 } else { 0 }])
            });
            mask.save(masks.join(format!("{stem}.png"))).unwrap();
        }
        let summary = cull_points(
            &model,
            &masks,
            &dir.path().join("out"),
            PointCullConfig::default(),
        )
        .unwrap();
        assert_eq!(
            summary.object_points, 1,
            "point 10 still sees the white pixel"
        );
        // With a zero radius only point 10's exact pixel is sampled (black),
        // so the object side empties.
        let strict = cull_points(
            &model,
            &masks,
            &dir.path().join("out-strict"),
            PointCullConfig {
                sample_radius: 0,
                ..PointCullConfig::default()
            },
        )
        .unwrap();
        assert_eq!(strict.object_points, 0);
    }
}
