//! Brush dataset assembly for the masked dual-training route (issue #8).
//!
//! Brush natively supports per-image masks: a `masks/` directory next to
//! `images/`, where black pixels are ignored and white pixels are kept
//! (`--invert-masks` flips that meaning). Route A needs two datasets built
//! from the *same* capture:
//!
//! - `dataset-object`: white = the object, so only the object is reconstructed;
//! - `dataset-background`: white = everything but the object.
//!
//! This module owns the assembly so the pipeline (and later the dual-training
//! orchestration in #9) never hand-copies frames. It also applies the mask
//! edge treatment route A calls for: a small erosion of the kept region, so
//! the ambiguous ring on the object silhouette is ignored by both datasets
//! instead of producing floaters in one of them.

use std::path::{Path, PathBuf};

use image::{GrayImage, ImageReader, Luma};

use crate::error::{Result, SplatError};

pub mod point_cull;

pub use point_cull::{PointCullConfig, PointCullSummary};

/// Historical single-dataset directory name, kept so an unmasked run produces
/// exactly the same layout as before this module existed.
pub const SINGLE_DATASET_NAME: &str = "dataset";

/// Which side of the per-frame mask a dataset should keep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaskPolarity {
    /// White mask pixels are the object: keep them.
    KeepObject,
    /// White mask pixels are the object: keep everything else.
    KeepBackground,
}

/// How a dataset's `masks/` directory should be derived from the sidecar masks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaskSpec {
    pub polarity: MaskPolarity,
    /// Erode the kept region by this many pixels so silhouettes are ignored by
    /// both datasets. 0 keeps every pixel the mask claims.
    pub erode_px: u8,
    /// Also split `sparse/0/points3D.bin` by the same masks (issue #19), so
    /// the background side no longer starts from a cloud that still contains
    /// the object. `false` restores the pre-#19 whole-file copy.
    pub cull_points: bool,
}

/// One dataset to assemble under the Brush work root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatasetSpec {
    /// Directory name under the Brush root, e.g. `dataset-object`.
    pub name: String,
    /// `None` assembles an unmasked dataset (the pre-existing behaviour).
    pub masks: Option<MaskSpec>,
}

impl DatasetSpec {
    pub fn plain(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            masks: None,
        }
    }

    /// Masked dataset with point culling disabled (the pre-#19 behaviour).
    /// Prefer [`DatasetSpec::masked_culling`] on the route-A path.
    pub fn masked(name: impl Into<String>, polarity: MaskPolarity, erode_px: u8) -> Self {
        Self::masked_culling(name, polarity, erode_px, false)
    }

    /// Masked dataset that also splits the initial point cloud by the masks.
    pub fn masked_culling(
        name: impl Into<String>,
        polarity: MaskPolarity,
        erode_px: u8,
        cull_points: bool,
    ) -> Self {
        Self {
            name: name.into(),
            masks: Some(MaskSpec {
                polarity,
                erode_px,
                cull_points,
            }),
        }
    }
}

/// Route-A pair with the issue #19 point-cloud cull enabled (the fix for the
/// background layer copying the object's appearance).
pub fn dual_dataset_specs(erode_px: u8) -> [DatasetSpec; 2] {
    dual_dataset_specs_with_culling(erode_px, true)
}

/// Route-A pair with culling toggled. `false` reproduces the 2026-11-24
/// baseline where both sides copied the whole point cloud.
pub fn dual_dataset_specs_with_culling(erode_px: u8, cull_points: bool) -> [DatasetSpec; 2] {
    [
        DatasetSpec::masked_culling(
            "dataset-object",
            MaskPolarity::KeepObject,
            erode_px,
            cull_points,
        ),
        DatasetSpec::masked_culling(
            "dataset-background",
            MaskPolarity::KeepBackground,
            erode_px,
            cull_points,
        ),
    ]
}

/// Route-A pair that copies the whole point cloud on both sides — the
/// pre-#19 baseline, kept for reproducing the 2026-11-24 acceptance runs.
pub fn dual_dataset_specs_unculled(erode_px: u8) -> [DatasetSpec; 2] {
    dual_dataset_specs_with_culling(erode_px, false)
}

/// Assembles `root/<spec.name>` with `images/`, `sparse/0/` and — when the spec
/// is masked — `masks/<frame stem>.png`.
///
/// `masks_dir` holds one sidecar mask per extracted frame, named after the
/// frame stem (`frame_000001.png` for `frame_000001.jpg`). Brush resolves masks
/// by stem inside a `masks/` component, so the assembled files keep that name.
pub async fn prepare_dataset(
    root: &Path,
    frames: &Path,
    model: &Path,
    masks_dir: Option<&Path>,
    spec: &DatasetSpec,
) -> Result<PathBuf> {
    if spec.masks.is_some() && masks_dir.is_none() {
        return Err(SplatError::Process(format!(
            "数据集 {} 需要逐帧 mask，但没有提供 mask 目录",
            spec.name
        )));
    }
    let dataset = root.join(&spec.name);
    let images = dataset.join("images");
    let sparse = dataset.join("sparse").join("0");
    tokio::fs::create_dir_all(&images).await?;
    tokio::fs::create_dir_all(&sparse).await?;

    let mut names = Vec::new();
    let mut entries = tokio::fs::read_dir(frames).await?;
    while let Some(entry) = entries.next_entry().await? {
        let source = entry.path();
        if !source.is_file() {
            continue;
        }
        let destination = images.join(entry.file_name());
        if tokio::fs::hard_link(&source, &destination).await.is_err() {
            tokio::fs::copy(&source, &destination).await?;
        }
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    if names.is_empty() {
        return Err(SplatError::Process(format!(
            "训练图片目录为空：{}",
            frames.display()
        )));
    }
    for name in ["cameras.bin", "images.bin"] {
        tokio::fs::copy(model.join(name), sparse.join(name)).await?;
    }
    // `points3D.bin` is either copied whole (plain datasets and the pre-#19
    // baseline) or split by the same masks that assemble `masks/`. Both masked
    // specs in a pair must agree: each side is one half of the same partition.
    let cull_points = spec.masks.is_some_and(|mask_spec| mask_spec.cull_points);
    if cull_points {
        let Some(masks_dir) = masks_dir else {
            return Err(SplatError::Process(format!(
                "数据集 {} 需要逐帧 mask，但没有提供 mask 目录",
                spec.name
            )));
        };
        cull_points_for_dataset(model, masks_dir, &sparse, spec).await?;
    } else {
        tokio::fs::copy(model.join("points3D.bin"), sparse.join("points3D.bin")).await?;
    }

    if let (Some(mask_spec), Some(masks_dir)) = (spec.masks, masks_dir) {
        let masks = dataset.join("masks");
        tokio::fs::create_dir_all(&masks).await?;
        for frame in &names {
            let stem = Path::new(frame)
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .ok_or_else(|| SplatError::Process(format!("训练图片缺少文件名：{frame}")))?;
            let source = masks_dir.join(format!("{stem}.png"));
            if !source.is_file() {
                return Err(SplatError::Process(format!(
                    "缺少逐帧 mask：{}（数据集 {} 需要每帧一张）",
                    source.display(),
                    spec.name
                )));
            }
            write_mask(&source, &masks.join(format!("{stem}.png")), mask_spec).await?;
        }
    }

    Ok(dataset)
}

/// Runs the point-cloud cull off the async runtime and installs the side's
/// subset as `sparse/0/points3D.bin`. Returns the partition summary so the
/// caller can log both sides' counts.
async fn cull_points_for_dataset(
    model: &Path,
    masks_dir: &Path,
    sparse: &Path,
    spec: &DatasetSpec,
) -> Result<PointCullSummary> {
    let mask_spec = spec
        .masks
        .expect("culling is only requested for masked datasets");
    let model = model.to_path_buf();
    let masks_dir = masks_dir.to_path_buf();
    let scratch = sparse.join(".cull");
    let destination = sparse.join("points3D.bin");
    let (points3D_object, points3D_background) = (
        scratch.join("points3D-object.bin"),
        scratch.join("points3D-background.bin"),
    );
    let polarity = mask_spec.polarity;
    let summary = tokio::task::spawn_blocking(move || -> Result<PointCullSummary> {
        let summary =
            point_cull::cull_points(&model, &masks_dir, &scratch, PointCullConfig::default())?;
        let chosen = match polarity {
            MaskPolarity::KeepObject => &points3D_object,
            MaskPolarity::KeepBackground => &points3D_background,
        };
        std::fs::rename(chosen, &destination)?;
        std::fs::remove_dir_all(&scratch)?;
        Ok(summary)
    })
    .await
    .map_err(|error| SplatError::Process(format!("点云裁剪线程失败：{error}")))??;
    Ok(summary)
}

/// Assembles every spec in order, returning the dataset roots.
pub async fn prepare_datasets(
    root: &Path,
    frames: &Path,
    model: &Path,
    masks_dir: Option<&Path>,
    specs: &[DatasetSpec],
) -> Result<Vec<PathBuf>> {
    let mut datasets = Vec::with_capacity(specs.len());
    for spec in specs {
        datasets.push(prepare_dataset(root, frames, model, masks_dir, spec).await?);
    }
    Ok(datasets)
}

/// Reads one sidecar mask, applies polarity and erosion, writes it as an 8-bit
/// binary PNG (`0` or `255`) that Brush can consume directly.
pub async fn write_mask(source: &Path, destination: &Path, spec: MaskSpec) -> Result<()> {
    let source = source.to_path_buf();
    let destination = destination.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let mask = read_gray(&source)?;
        let transformed = transform_mask(&mask, spec);
        transformed.save(&destination).map_err(|error| {
            SplatError::Process(format!(
                "写入 Mask 失败：{}：{error}",
                destination.display()
            ))
        })?;
        Ok(())
    })
    .await
    .map_err(|error| SplatError::Process(format!("Mask 处理线程失败：{error}")))?
}

fn read_gray(path: &Path) -> Result<GrayImage> {
    let decoded = ImageReader::open(path)
        .map_err(|error| SplatError::Process(format!("无法读取 Mask {}：{error}", path.display())))?
        .with_guessed_format()
        .map_err(|error| SplatError::Process(format!("无法识别 Mask {}：{error}", path.display())))?
        .decode()
        .map_err(|error| {
            SplatError::Process(format!("无法解码 Mask {}：{error}", path.display()))
        })?;
    Ok(decoded.into_luma8())
}

/// Polarity then erosion: `white` marks the *kept* pixels of the produced mask.
pub fn transform_mask(mask: &GrayImage, spec: MaskSpec) -> GrayImage {
    let inverted = spec.polarity == MaskPolarity::KeepBackground;
    let binarised = binarise(mask, inverted);
    if spec.erode_px == 0 {
        binarised
    } else {
        erode(&binarised, u32::from(spec.erode_px))
    }
}

/// Thresholds at 128 and optionally flips the meaning of white.
fn binarise(mask: &GrayImage, invert: bool) -> GrayImage {
    GrayImage::from_fn(mask.width(), mask.height(), |x, y| {
        let kept = mask.get_pixel(x, y)[0] >= 128;
        let kept = if invert { !kept } else { kept };
        Luma([if kept { 255 } else { 0 }])
    })
}

/// Chebyshev-radius erosion of the white region (a pixel survives only when
/// every neighbour within `radius` is white). Separable, so cost is O(w·h·r).
pub fn erode(mask: &GrayImage, radius: u32) -> GrayImage {
    if radius == 0 {
        return mask.clone();
    }
    let (width, height) = mask.dimensions();
    let radius = radius as i64;
    let mut horizontal = GrayImage::new(width, height);
    for y in 0..height {
        for x in 0..width {
            let mut kept = true;
            let mut dx = -radius;
            while dx <= radius {
                let sx = x as i64 + dx;
                if sx < 0 || sx >= width as i64 || mask.get_pixel(sx as u32, y)[0] == 0 {
                    kept = false;
                    break;
                }
                dx += 1;
            }
            if kept {
                horizontal.put_pixel(x, y, Luma([255]));
            }
        }
    }
    let mut eroded = GrayImage::new(width, height);
    for y in 0..height {
        for x in 0..width {
            let mut kept = true;
            let mut dy = -radius;
            while dy <= radius {
                let sy = y as i64 + dy;
                if sy < 0 || sy >= height as i64 || horizontal.get_pixel(x, sy as u32)[0] == 0 {
                    kept = false;
                    break;
                }
                dy += 1;
            }
            if kept {
                eroded.put_pixel(x, y, Luma([255]));
            }
        }
    }
    eroded
}

/// Count of pixels marked "keep" — used by the CLI to report mask coverage.
pub fn kept_pixels(mask: &GrayImage) -> u64 {
    mask.pixels().filter(|pixel| pixel[0] > 0).count() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_frame(dir: &Path, stem: &str) {
        std::fs::create_dir_all(dir).unwrap();
        image::RgbImage::new(8, 8)
            .save(dir.join(format!("{stem}.jpg")))
            .unwrap();
    }

    fn write_sparse(model: &Path) {
        std::fs::create_dir_all(model).unwrap();
        for name in ["cameras.bin", "images.bin", "points3D.bin"] {
            std::fs::write(model.join(name), b"stub").unwrap();
        }
    }

    use std::io::Write;

    /// Miniature but real COLMAP model for the point-cull path (issue #19):
    /// one SIMPLE_RADIAL camera (64x48), two identity-pose frames, and two
    /// points — one projecting into the white mask square, one outside it.
    ///
    /// Returns the byte blob of `points3D.bin` so a test can hash it.
    fn write_cullable_model(model: &Path) -> Vec<u8> {
        std::fs::create_dir_all(model).unwrap();
        let mut cameras = std::fs::File::create(model.join("cameras.bin")).unwrap();
        cameras.write_all(&1_u64.to_le_bytes()).unwrap();
        cameras.write_all(&7_u32.to_le_bytes()).unwrap();
        cameras.write_all(&2_i32.to_le_bytes()).unwrap(); // SIMPLE_RADIAL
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
            // qvec = identity (w, x, y, z), tvec = zero.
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

        let mut points = Vec::new();
        points.extend_from_slice(&2_u64.to_le_bytes());
        for (id, position) in [(10_u64, [0.0_f64, 0.0, 5.0]), (20, [0.1, 0.0, 5.0])] {
            points.extend_from_slice(&id.to_le_bytes());
            for value in position {
                points.extend_from_slice(&value.to_le_bytes());
            }
            points.extend_from_slice(&[9_u8, 8, 7]);
            points.extend_from_slice(&0.5_f64.to_le_bytes());
            points.extend_from_slice(&2_u64.to_le_bytes());
            for image_id in [1_i32, 2] {
                points.extend_from_slice(&image_id.to_le_bytes());
                points.extend_from_slice(&0_i32.to_le_bytes());
            }
        }
        std::fs::write(model.join("points3D.bin"), &points).unwrap();
        points
    }

    /// 64x48 mask that is white only around pixel (32, 24).
    fn object_sidecar_mask() -> GrayImage {
        GrayImage::from_fn(64, 48, |x, y| {
            let inside = (28..=36).contains(&x) && (20..=28).contains(&y);
            Luma([if inside { 255 } else { 0 }])
        })
    }

    fn point_count(path: &Path) -> u64 {
        let blob = std::fs::read(path).unwrap();
        u64::from_le_bytes(blob[..8].try_into().unwrap())
    }

    fn hash(path: &Path) -> Vec<u8> {
        use sha2::{Digest, Sha256};
        Sha256::digest(std::fs::read(path).unwrap()).to_vec()
    }

    #[tokio::test]
    async fn dual_datasets_partition_the_initial_point_cloud_by_mask() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("brush");
        let frames = dir.path().join("frames");
        let model = dir.path().join("sparse-model");
        let masks = dir.path().join("sidecar-masks");
        write_frame(&frames, "frame_000001");
        write_frame(&frames, "frame_000002");
        write_cullable_model(&model);
        std::fs::create_dir_all(&masks).unwrap();
        for stem in ["frame_000001", "frame_000002"] {
            object_sidecar_mask()
                .save(masks.join(format!("{stem}.png")))
                .unwrap();
        }

        let datasets =
            prepare_datasets(&root, &frames, &model, Some(&masks), &dual_dataset_specs(0))
                .await
                .unwrap();

        let source = model.join("points3D.bin");
        let object = datasets[0].join("sparse/0/points3D.bin");
        let background = datasets[1].join("sparse/0/points3D.bin");
        assert_eq!(point_count(&source), 2);
        assert_eq!(
            point_count(&object),
            1,
            "the point inside the mask belongs to the object side"
        );
        assert_eq!(
            point_count(&background),
            1,
            "the point outside the mask belongs to the background side"
        );
        assert_eq!(
            point_count(&object) + point_count(&background),
            point_count(&source),
            "the two subsets must partition the source"
        );
        assert_ne!(hash(&object), hash(&background));
        assert_ne!(hash(&object), hash(&source));
        assert_ne!(hash(&background), hash(&source));
        // Each side keeps its own point id intact.
        assert_eq!(
            &std::fs::read(&object).unwrap()[8..16],
            &10_u64.to_le_bytes()
        );
        assert_eq!(
            &std::fs::read(&background).unwrap()[8..16],
            &20_u64.to_le_bytes()
        );
    }

    #[tokio::test]
    async fn plain_dataset_copies_the_point_cloud_verbatim() {
        let dir = tempfile::tempdir().unwrap();
        let frames = dir.path().join("frames");
        let model = dir.path().join("sparse-model");
        write_frame(&frames, "frame_000001");
        write_cullable_model(&model);
        let source = model.join("points3D.bin");
        let before = hash(&source);

        let dataset = prepare_dataset(
            &dir.path().join("brush"),
            &frames,
            &model,
            None,
            &DatasetSpec::plain(SINGLE_DATASET_NAME),
        )
        .await
        .unwrap();

        assert_eq!(hash(&dataset.join("sparse/0/points3D.bin")), before);
    }

    #[tokio::test]
    async fn masked_dataset_with_culling_disabled_keeps_the_whole_cloud() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("brush");
        let frames = dir.path().join("frames");
        let model = dir.path().join("sparse-model");
        let masks = dir.path().join("sidecar-masks");
        write_frame(&frames, "frame_000001");
        write_cullable_model(&model);
        std::fs::create_dir_all(&masks).unwrap();
        object_sidecar_mask()
            .save(masks.join("frame_000001.png"))
            .unwrap();
        let before = hash(&model.join("points3D.bin"));

        let datasets = prepare_datasets(
            &root,
            &frames,
            &model,
            Some(&masks),
            &dual_dataset_specs_unculled(0),
        )
        .await
        .unwrap();

        for dataset in &datasets {
            assert_eq!(
                hash(&dataset.join("sparse/0/points3D.bin")),
                before,
                "disabling the cull must be byte-identical to the pre-#19 copy"
            );
        }
    }

    #[tokio::test]
    async fn culled_datasets_reject_a_multi_camera_model() {
        let dir = tempfile::tempdir().unwrap();
        let frames = dir.path().join("frames");
        let model = dir.path().join("sparse-model");
        let masks = dir.path().join("sidecar-masks");
        write_frame(&frames, "frame_000001");
        write_cullable_model(&model);
        // Declare two cameras by appending one; `read_camera_intrinsics` must
        // refuse rather than project with the wrong intrinsics.
        let cameras = model.join("cameras.bin");
        let mut blob = std::fs::read(&cameras).unwrap();
        blob[..8].copy_from_slice(&2_u64.to_le_bytes());
        blob.extend_from_slice(&8_u32.to_le_bytes());
        blob.extend_from_slice(&2_i32.to_le_bytes());
        blob.extend_from_slice(&64_u64.to_le_bytes());
        blob.extend_from_slice(&48_u64.to_le_bytes());
        for value in [800.0_f64, 32.0, 24.0, 0.0] {
            blob.extend_from_slice(&value.to_le_bytes());
        }
        std::fs::write(&cameras, blob).unwrap();
        std::fs::create_dir_all(&masks).unwrap();
        object_sidecar_mask()
            .save(masks.join("frame_000001.png"))
            .unwrap();

        let error = prepare_dataset(
            &dir.path().join("brush"),
            &frames,
            &model,
            Some(&masks),
            &DatasetSpec::masked_culling("dataset-object", MaskPolarity::KeepObject, 0, true),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("一台共享相机"), "{error}");
    }

    #[tokio::test]
    async fn culled_datasets_reject_a_mask_at_the_wrong_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let frames = dir.path().join("frames");
        let model = dir.path().join("sparse-model");
        let masks = dir.path().join("sidecar-masks");
        write_frame(&frames, "frame_000001");
        write_cullable_model(&model);
        std::fs::create_dir_all(&masks).unwrap();
        GrayImage::from_pixel(16, 16, Luma([255]))
            .save(masks.join("frame_000001.png"))
            .unwrap();

        let error = prepare_dataset(
            &dir.path().join("brush"),
            &frames,
            &model,
            Some(&masks),
            &DatasetSpec::masked_culling("dataset-object", MaskPolarity::KeepObject, 0, true),
        )
        .await
        .unwrap_err();
        assert!(
            error.to_string().contains("与相机分辨率 64x48 不一致"),
            "{error}"
        );
    }

    /// White square in the middle of a black 8x8 mask.
    fn square_mask(inset: u32, size: u32) -> GrayImage {
        GrayImage::from_fn(size, size, |x, y| {
            let inside = x >= inset && y >= inset && x < size - inset && y < size - inset;
            Luma([if inside { 255 } else { 0 }])
        })
    }

    #[test]
    fn background_polarity_inverts_the_kept_region() {
        let object = transform_mask(
            &square_mask(2, 8),
            MaskSpec {
                polarity: MaskPolarity::KeepObject,
                erode_px: 0,
                cull_points: false,
            },
        );
        let background = transform_mask(
            &square_mask(2, 8),
            MaskSpec {
                polarity: MaskPolarity::KeepBackground,
                erode_px: 0,
                cull_points: false,
            },
        );
        assert_eq!(object.get_pixel(4, 4)[0], 255);
        assert_eq!(background.get_pixel(4, 4)[0], 0);
        assert_eq!(object.get_pixel(0, 0)[0], 0);
        assert_eq!(background.get_pixel(0, 0)[0], 255);
        // With no erosion the two sides partition the frame exactly.
        for y in 0..8 {
            for x in 0..8 {
                assert_eq!(
                    u16::from(object.get_pixel(x, y)[0]) + u16::from(background.get_pixel(x, y)[0]),
                    255,
                    "pixel ({x},{y}) is not partitioned"
                );
            }
        }
    }

    #[test]
    fn erosion_shrinks_the_kept_region_by_the_requested_radius() {
        let mask = square_mask(2, 8);
        let kept = kept_pixels(&erode(&mask, 1));
        // 4x4 square erodes to 2x2.
        assert_eq!(kept, 4);
        let kept_two = kept_pixels(&erode(&mask, 2));
        assert_eq!(kept_two, 0);
    }

    #[test]
    fn erosion_ignores_grey_noise_below_the_threshold() {
        let noisy = GrayImage::from_fn(4, 4, |_, _| Luma([127]));
        let transformed = transform_mask(
            &noisy,
            MaskSpec {
                polarity: MaskPolarity::KeepObject,
                erode_px: 1,
                cull_points: false,
            },
        );
        assert_eq!(kept_pixels(&transformed), 0);
    }

    #[tokio::test]
    async fn assembled_object_dataset_links_frames_copies_model_and_renames_masks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("brush");
        let frames = dir.path().join("frames");
        let model = dir.path().join("sparse-model");
        let masks = dir.path().join("sidecar-masks");
        write_frame(&frames, "frame_000001");
        write_frame(&frames, "frame_000002");
        write_cullable_model(&model);
        std::fs::create_dir_all(&masks).unwrap();
        object_sidecar_mask()
            .save(masks.join("frame_000001.png"))
            .unwrap();
        object_sidecar_mask()
            .save(masks.join("frame_000002.png"))
            .unwrap();

        // The cull needs a real model, but this test is about format/mask
        // reaching the layout, so it exercises the pre-#19 copy path.
        let dataset = prepare_dataset(
            &root,
            &frames,
            &model,
            Some(&masks),
            &DatasetSpec::masked("dataset-object", MaskPolarity::KeepObject, 0),
        )
        .await
        .unwrap();

        assert_eq!(dataset, root.join("dataset-object"));
        assert!(dataset.join("images/frame_000001.jpg").is_file());
        assert!(dataset.join("images/frame_000002.jpg").is_file());
        assert!(dataset.join("sparse/0/images.bin").is_file());
        // Brush resolves masks by stem inside a `masks/` component.
        let mask = read_gray(&dataset.join("masks/frame_000001.png")).unwrap();
        assert_eq!(mask.dimensions(), (64, 48));
        assert_eq!(kept_pixels(&mask), 9 * 9);
    }

    #[tokio::test]
    async fn dual_datasets_keep_complementary_regions_of_the_same_capture() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("brush");
        let frames = dir.path().join("frames");
        let model = dir.path().join("sparse-model");
        let masks = dir.path().join("sidecar-masks");
        write_frame(&frames, "frame_000001");
        write_sparse(&model);
        std::fs::create_dir_all(&masks).unwrap();
        square_mask(2, 8)
            .save(masks.join("frame_000001.png"))
            .unwrap();

        let datasets = prepare_datasets(
            &root,
            &frames,
            &model,
            Some(&masks),
            &dual_dataset_specs_unculled(0),
        )
        .await
        .unwrap();

        assert_eq!(datasets.len(), 2);
        let object = read_gray(&root.join("dataset-object/masks/frame_000001.png")).unwrap();
        let background =
            read_gray(&root.join("dataset-background/masks/frame_000001.png")).unwrap();
        assert_eq!(kept_pixels(&object), 16);
        assert_eq!(kept_pixels(&background), 48);
        for y in 0..8 {
            for x in 0..8 {
                assert_eq!(
                    u16::from(object.get_pixel(x, y)[0]) + u16::from(background.get_pixel(x, y)[0]),
                    255
                );
            }
        }
    }

    #[tokio::test]
    async fn masked_dataset_without_masks_directory_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let frames = dir.path().join("frames");
        let model = dir.path().join("sparse-model");
        write_frame(&frames, "frame_000001");
        write_sparse(&model);
        let error = prepare_dataset(
            &dir.path().join("brush"),
            &frames,
            &model,
            None,
            &DatasetSpec::masked("dataset-object", MaskPolarity::KeepObject, 0),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("需要逐帧 mask"));
    }

    #[tokio::test]
    async fn a_missing_per_frame_mask_fails_the_dataset() {
        let dir = tempfile::tempdir().unwrap();
        let frames = dir.path().join("frames");
        let model = dir.path().join("sparse-model");
        let masks = dir.path().join("sidecar-masks");
        write_frame(&frames, "frame_000001");
        write_frame(&frames, "frame_000002");
        write_sparse(&model);
        std::fs::create_dir_all(&masks).unwrap();
        square_mask(2, 8)
            .save(masks.join("frame_000001.png"))
            .unwrap();
        let error = prepare_dataset(
            &dir.path().join("brush"),
            &frames,
            &model,
            Some(&masks),
            &DatasetSpec::masked("dataset-object", MaskPolarity::KeepObject, 0),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("frame_000002"));
    }

    #[tokio::test]
    async fn plain_dataset_has_no_masks_directory() {
        let dir = tempfile::tempdir().unwrap();
        let frames = dir.path().join("frames");
        let model = dir.path().join("sparse-model");
        write_frame(&frames, "frame_000001");
        write_sparse(&model);
        let dataset = prepare_dataset(
            &dir.path().join("brush"),
            &frames,
            &model,
            None,
            &DatasetSpec::plain(SINGLE_DATASET_NAME),
        )
        .await
        .unwrap();
        assert!(dataset.join("images/frame_000001.jpg").is_file());
        assert!(!dataset.join("masks").exists());
    }
}
