//! Tauri command: M1 object mesh export (issue #20).
//!
//! Drives the same `build_object_mesh_reported` + `publish_mesh_glb` pair the
//! `objmesh_mesh --publish` CLI uses, so an App-side export and a CLI export
//! of the same project are the same mesh (`MeshSummary` matches field by
//! field). The command only ever writes `assets/object-01.glb` plus the
//! manifest entry: `object-01.ply`, `background.ply` and `final.ply` are read
//! only.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tauri::{Emitter, State};
use uuid::Uuid;

use crate::commands::{catalog, parse_project_id, PreviewController};
use crate::error::{Result, SplatError};
use crate::reconstruction::mesh::pipeline::{
    build_object_mesh_reported, publish_mesh_glb, MeshEvent, MeshOptions, MeshSummary,
};

/// COLMAP sparse model directory inside a project (same layout the B3 split
/// reads: `ObjectSplitInputs::from_project_root`).
const COLMAP_MODEL_RELATIVE: &str = "work/colmap/sparse/0";

/// Mesh export parameters the frontend may override (issue #20).
///
/// Missing fields fall back to the `MeshOptions::default()` values, so
/// `None` reproduces `objmesh_mesh --publish` with no tuning flags.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportObjectMeshParams {
    /// TSDF voxel edge in scene units. When absent, derived from the object
    /// AABB as `longest_edge / resolution`.
    pub voxel_size: Option<f64>,
    /// Voxels along the object's longest edge when `voxelSize` is absent.
    pub resolution: Option<usize>,
    pub truncation_voxels: Option<f64>,
    pub min_observations: Option<u32>,
    /// Simplify to this share of the extracted triangles, in `(0, 1]`.
    pub simplify_ratio: Option<f64>,
    /// Simplify down to at most this many triangles (`simplifyRatio` wins
    /// when both are given, matching the CLI).
    pub target_triangles: Option<usize>,
    /// Drop connected components holding less than this share of the
    /// triangles (`0..=1`).
    pub min_component_ratio: Option<f64>,
    pub keep_largest_only: Option<bool>,
    /// Rescale the longest mesh edge to this many millimetres.
    pub scale_mm: Option<f64>,
    /// `(measured scene units, known millimetres)` calibration pair.
    pub scale_from_mm_ref: Option<(f64, f64)>,
}

impl ExportObjectMeshParams {
    /// Resolves the request into `MeshOptions`, rejecting non-finite and
    /// out-of-range values up front so the error names the offending field.
    fn resolve(self) -> Result<MeshOptions> {
        let mut options = MeshOptions::default();
        let finite = |value: f64, name: &str| -> Result<f64> {
            if value.is_finite() {
                Ok(value)
            } else {
                Err(SplatError::Process(format!(
                    "网格参数 {name} 必须是有限数值"
                )))
            }
        };
        if let Some(value) = self.voxel_size {
            let value = finite(value, "voxelSize")?;
            if value <= 0.0 {
                return Err(SplatError::Process("网格参数 voxelSize 必须大于 0".into()));
            }
            options.voxel_size = Some(value);
        }
        if let Some(value) = self.resolution {
            if value == 0 {
                return Err(SplatError::Process("网格参数 resolution 必须大于 0".into()));
            }
            options.resolution = value;
        }
        if let Some(value) = self.truncation_voxels {
            let value = finite(value, "truncationVoxels")?;
            if value <= 0.0 {
                return Err(SplatError::Process(
                    "网格参数 truncationVoxels 必须大于 0".into(),
                ));
            }
            options.truncation_voxels = value;
        }
        if let Some(value) = self.min_observations {
            options.min_observations = value;
        }
        if let Some(value) = self.simplify_ratio {
            let value = finite(value, "simplifyRatio")?;
            if !(value > 0.0 && value <= 1.0) {
                return Err(SplatError::Process(
                    "网格参数 simplifyRatio 必须在 (0, 1] 内".into(),
                ));
            }
            options.simplify_ratio = Some(value);
        }
        if let Some(value) = self.target_triangles {
            if value == 0 {
                return Err(SplatError::Process(
                    "网格参数 targetTriangles 必须大于 0".into(),
                ));
            }
            options.target_triangles = Some(value);
        }
        if let Some(value) = self.min_component_ratio {
            let value = finite(value, "minComponentRatio")?;
            if !(0.0..=1.0).contains(&value) {
                return Err(SplatError::Process(
                    "网格参数 minComponentRatio 必须在 0..1 内".into(),
                ));
            }
            options.min_component_ratio = Some(value);
        }
        if self.keep_largest_only == Some(true) {
            options.keep_largest_only = true;
        }
        if let Some(value) = self.scale_mm {
            let value = finite(value, "scaleMm")?;
            if value <= 0.0 {
                return Err(SplatError::Process("网格参数 scaleMm 必须大于 0".into()));
            }
            options.scale_mm = Some(value);
        }
        if let Some((measured, millimetres)) = self.scale_from_mm_ref {
            let measured = finite(measured, "scaleFromMmRef")?;
            let millimetres = finite(millimetres, "scaleFromMmRef")?;
            if !(measured > 0.0 && millimetres > 0.0) {
                return Err(SplatError::Process(
                    "网格参数 scaleFromMmRef 需要两个正数：实测长度与毫米".into(),
                ));
            }
            options.scale_from_mm_ref = Some((measured, millimetres));
        }
        Ok(options)
    }
}

/// Test-only handle on the private resolver.
#[cfg(test)]
impl ExportObjectMeshParams {
    fn resolved_for_test(self) -> Result<MeshOptions> {
        self.resolve()
    }
}

/// Progress payload emitted as `mesh-export-progress`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MeshExportProgress {
    pub project_id: Uuid,
    /// `rendering`, `fusing`, `surface`, `post`, `publishing`, `done`.
    pub stage: &'static str,
    pub frame_index: Option<u64>,
    pub frame_count: u64,
    pub progress: f64,
}

/// Maps a `MeshEvent` onto the frontend progress payload.
///
/// Frame events carry the frame index; the remaining stage events carry only
/// their percentage. `frame_count` is filled in by the command (it is not
/// known until the first frame event arrives).
pub struct MeshProgress {
    pub stage: &'static str,
    pub frame_index: Option<u64>,
    pub frame_count: u64,
    pub progress: f64,
}

impl MeshProgress {
    pub fn from_event(event: &MeshEvent<'_>, frame_count_so_far: u64) -> Self {
        match event {
            MeshEvent::FramesRendering {
                frame_index,
                frame_count,
                ..
            } => Self {
                stage: "rendering",
                frame_index: Some(*frame_index),
                frame_count: *frame_count,
                progress: 5.0 + 75.0 * (*frame_index + 1) as f64 / (*frame_count).max(1) as f64,
            },
            MeshEvent::FramesRendered { frame_count } => Self {
                stage: "rendering",
                frame_index: None,
                frame_count: *frame_count,
                progress: 80.0,
            },
            MeshEvent::Fusing => Self {
                stage: "fusing",
                frame_index: None,
                frame_count: frame_count_so_far,
                progress: 82.0,
            },
            MeshEvent::Fused { .. } => Self {
                stage: "fusing",
                frame_index: None,
                frame_count: frame_count_so_far,
                progress: 88.0,
            },
            MeshEvent::ExtractingSurface => Self {
                stage: "surface",
                frame_index: None,
                frame_count: frame_count_so_far,
                progress: 90.0,
            },
            MeshEvent::PostProcessing => Self {
                stage: "post",
                frame_index: None,
                frame_count: frame_count_so_far,
                progress: 94.0,
            },
            MeshEvent::Built => Self {
                stage: "publishing",
                frame_index: None,
                frame_count: frame_count_so_far,
                progress: 97.0,
            },
        }
    }
}

/// Result of `export_object_mesh`, as sent to the frontend. Mirrors the
/// `MeshSummary` JSON the CLI prints plus the project id.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportObjectMeshResult {
    pub project_id: Uuid,
    pub splats: u64,
    pub frames: usize,
    pub voxels_fused: u64,
    pub vertices: usize,
    pub triangles: usize,
    pub bbox: [[f64; 3]; 2],
    pub object_bbox: [[f64; 3]; 2],
    pub voxel_size: f64,
    pub components: usize,
    pub components_removed: usize,
    pub vertices_before_simplify: Option<usize>,
    pub triangles_before_simplify: Option<usize>,
    pub scale_factor: f64,
    pub units: String,
    /// Absolute path of the published `assets/object-01.glb`.
    pub glb_path: PathBuf,
    pub manifest_path: PathBuf,
}

impl ExportObjectMeshResult {
    fn from_summary(project_id: Uuid, summary: MeshSummary, manifest_path: PathBuf) -> Self {
        Self {
            project_id,
            splats: summary.splats,
            frames: summary.frames,
            voxels_fused: summary.voxels_fused,
            vertices: summary.vertices,
            triangles: summary.triangles,
            bbox: summary.bbox,
            object_bbox: summary.object_bbox,
            voxel_size: summary.voxel_size,
            components: summary.components,
            components_removed: summary.components_removed,
            vertices_before_simplify: summary.vertices_before_simplify,
            triangles_before_simplify: summary.triangles_before_simplify,
            scale_factor: summary.scale_factor,
            units: summary.units,
            glb_path: PathBuf::from(summary.out),
            manifest_path,
        }
    }
}

/// Runs the export for a project root with the given options and progress
/// callbacks. The Tauri command and the tests both drive this, so the App path
/// is the CLI path.
pub fn export_object_mesh_at(
    project_root: &Path,
    options: &MeshOptions,
    check_cancelled: &dyn Fn() -> Result<()>,
    on_event: &mut dyn FnMut(MeshEvent<'_>),
) -> Result<MeshSummary> {
    let model_dir = project_root.join(COLMAP_MODEL_RELATIVE);
    let build =
        build_object_mesh_reported(project_root, &model_dir, options, check_cancelled, on_event)?;
    // A cancelled run must not publish even if the cancellation landed after
    // the build finished: `publish_mesh_glb` writes the GLB and the manifest
    // entry, which the ticket says a cancelled task must not leave behind.
    check_cancelled()?;
    publish_mesh_glb(project_root, &build)
}

/// Exports `assets/object-01.glb` from the project's `assets/object-01.ply`
/// (issue #20).
///
/// Shares the export mutex with the split and the model/video exports: all of
/// them write into `assets/`. The whole build runs on the blocking pool and
/// reports per-frame progress through `mesh-export-progress`. Cancelling via
/// `cancel_object_mesh_export` stops the depth loop, publishes nothing and
/// leaves no dot-temp behind.
#[tauri::command]
pub async fn export_object_mesh(
    app: tauri::AppHandle,
    state: State<'_, PreviewController>,
    project_id: String,
    params: Option<ExportObjectMeshParams>,
) -> Result<ExportObjectMeshResult> {
    let id = parse_project_id(&project_id)?;
    let options = params.unwrap_or_default().resolve()?;
    let _export_guard = state.export.lock().await;
    let (root, _source, _metadata) = catalog::registered_final_ply_for_project(id).await?;
    let emitter = app.clone();
    let frame_count_store = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let cancel = tokio_util::sync::CancellationToken::new();
    *state.mesh_export_cancel.lock().await = Some(cancel.clone());
    let build_cancel = cancel.clone();
    let build_root = root.clone();
    let result = tokio::task::spawn_blocking(move || {
        let check_cancelled = || {
            if build_cancel.is_cancelled() {
                Err(SplatError::Cancelled)
            } else {
                Ok(())
            }
        };
        export_object_mesh_at(&build_root, &options, &check_cancelled, &mut |event| {
            let frames = frame_count_store.load(Ordering::Relaxed);
            let payload = MeshProgress::from_event(&event, frames);
            let frames = payload.frame_count.max(frames);
            frame_count_store.store(frames, Ordering::Relaxed);
            let _ = emitter.emit(
                "mesh-export-progress",
                MeshExportProgress {
                    project_id: id,
                    stage: payload.stage,
                    frame_index: payload.frame_index,
                    frame_count: frames,
                    progress: payload.progress,
                },
            );
        })
    })
    .await
    .map_err(|error| SplatError::Process(format!("网格导出线程失败：{error}")));
    *state.mesh_export_cancel.lock().await = None;
    let summary = result??;

    let manifest_path = root
        .join(crate::reconstruction::assets::ASSETS_DIR)
        .join("manifest.json");
    let result = ExportObjectMeshResult::from_summary(id, summary, manifest_path);
    let _ = app.emit(
        "mesh-export-progress",
        MeshExportProgress {
            project_id: id,
            stage: "done",
            frame_index: None,
            frame_count: result.frames as u64,
            progress: 100.0,
        },
    );
    Ok(result)
}

/// Cancels the mesh export currently running, if any (issue #20).
///
/// Sets the token `export_object_mesh` polls once per rendered frame: the
/// build then returns `SplatError::Cancelled`, publishes neither a GLB nor a
/// manifest entry, and leaves the previous assets untouched.
#[tauri::command]
pub async fn cancel_object_mesh_export(state: State<'_, PreviewController>) -> Result<()> {
    if let Some(cancel) = state.mesh_export_cancel.lock().await.as_ref() {
        cancel.cancel();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_params_reproduce_the_cli_defaults() {
        let options = ExportObjectMeshParams::default()
            .resolved_for_test()
            .unwrap();
        assert_eq!(options.voxel_size, MeshOptions::default().voxel_size);
        assert_eq!(options.resolution, MeshOptions::default().resolution);
        assert_eq!(options.depth_scale, MeshOptions::default().depth_scale);
        assert_eq!(
            options.min_observations,
            MeshOptions::default().min_observations
        );
    }

    #[test]
    fn params_are_carried_into_the_mesh_options() {
        let options = ExportObjectMeshParams {
            voxel_size: Some(0.05),
            resolution: Some(128),
            simplify_ratio: Some(0.5),
            min_component_ratio: Some(0.02),
            keep_largest_only: Some(true),
            scale_from_mm_ref: Some((6.65, 1000.0)),
            ..ExportObjectMeshParams::default()
        }
        .resolved_for_test()
        .unwrap();
        assert_eq!(options.voxel_size, Some(0.05));
        assert_eq!(options.resolution, 128);
        assert_eq!(options.simplify_ratio, Some(0.5));
        assert_eq!(options.min_component_ratio, Some(0.02));
        assert!(options.keep_largest_only);
        assert_eq!(options.scale_from_mm_ref, Some((6.65, 1000.0)));
    }

    #[test]
    fn out_of_range_values_are_rejected_by_name() {
        let error = ExportObjectMeshParams {
            voxel_size: Some(0.0),
            ..ExportObjectMeshParams::default()
        }
        .resolved_for_test()
        .unwrap_err();
        assert!(error.to_string().contains("voxelSize"), "{error}");

        let error = ExportObjectMeshParams {
            resolution: Some(0),
            ..ExportObjectMeshParams::default()
        }
        .resolved_for_test()
        .unwrap_err();
        assert!(error.to_string().contains("resolution"), "{error}");

        let error = ExportObjectMeshParams {
            simplify_ratio: Some(1.5),
            ..ExportObjectMeshParams::default()
        }
        .resolved_for_test()
        .unwrap_err();
        assert!(error.to_string().contains("simplifyRatio"), "{error}");

        let error = ExportObjectMeshParams {
            min_component_ratio: Some(-0.1),
            ..ExportObjectMeshParams::default()
        }
        .resolved_for_test()
        .unwrap_err();
        assert!(error.to_string().contains("minComponentRatio"), "{error}");

        let error = ExportObjectMeshParams {
            voxel_size: Some(f64::NAN),
            ..ExportObjectMeshParams::default()
        }
        .resolved_for_test()
        .unwrap_err();
        assert!(error.to_string().contains("voxelSize"), "{error}");
    }

    /// The App-side export path (`export_object_mesh_at`, the one the command
    /// calls) produces the same mesh as the CLI — same build, same publish.
    #[test]
    fn export_path_publishes_the_same_mesh_as_the_cli_path() {
        use crate::reconstruction::assets::{read_manifest, sha256_file, AssetFormat};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        crate::reconstruction::mesh::pipeline::tests_support::sphere_project(root, 8_000);
        let options = MeshOptions {
            voxel_size: Some(0.06),
            min_observations: 1,
            depth_scale: 2,
            ..MeshOptions::default()
        };

        // CLI: build_object_mesh + publish_mesh_glb, exactly as bin/objmesh_mesh.
        let cli_build = crate::reconstruction::mesh::pipeline::build_object_mesh(
            root,
            &root.join(COLMAP_MODEL_RELATIVE),
            &options,
        )
        .unwrap();
        let cli_summary =
            crate::reconstruction::mesh::pipeline::publish_mesh_glb(root, &cli_build).unwrap();
        let cli_glb = std::fs::read(root.join("assets/object-01.glb")).unwrap();
        let cli_sha = sha256_file(&root.join("assets/object-01.glb")).unwrap();

        // App: the same publish through the command's helper.
        let summary = export_object_mesh_at(root, &options, &|| Ok(()), &mut |_| {}).unwrap();
        assert_eq!(summary.splats, cli_summary.splats);
        assert_eq!(summary.frames, cli_summary.frames);
        assert_eq!(summary.voxels_fused, cli_summary.voxels_fused);
        assert_eq!(summary.vertices, cli_summary.vertices);
        assert_eq!(summary.triangles, cli_summary.triangles);
        assert_eq!(summary.components, cli_summary.components);
        assert_eq!(summary.bbox, cli_summary.bbox);
        assert_eq!(summary.object_bbox, cli_summary.object_bbox);
        assert_eq!(summary.voxel_size, cli_summary.voxel_size);
        assert_eq!(summary.units, cli_summary.units);
        assert_eq!(summary.scale_factor, cli_summary.scale_factor);
        assert_eq!(
            summary.out,
            root.join("assets")
                .join("object-01.glb")
                .display()
                .to_string()
        );

        // The published file is byte-identical to the CLI's.
        assert_eq!(
            std::fs::read(root.join("assets/object-01.glb")).unwrap(),
            cli_glb
        );
        assert_eq!(
            sha256_file(&root.join("assets/object-01.glb")).unwrap(),
            cli_sha
        );

        // And the manifest carries one GLB entry, not two.
        let manifest = read_manifest(&root.join("assets")).unwrap().unwrap();
        assert_eq!(
            manifest
                .assets
                .iter()
                .filter(|entry| entry.format == AssetFormat::Glb)
                .count(),
            1
        );
        assert_eq!(
            manifest
                .assets
                .iter()
                .find(|entry| entry.format == AssetFormat::Glb)
                .and_then(|entry| entry.triangle_count),
            Some(summary.triangles as u64)
        );
    }

    /// A cancelled export publishes nothing even when the build itself finished.
    #[test]
    fn a_cancelled_export_publishes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        crate::reconstruction::mesh::pipeline::tests_support::sphere_project(root, 4_000);
        let options = MeshOptions {
            voxel_size: Some(0.1),
            min_observations: 1,
            depth_scale: 2,
            ..MeshOptions::default()
        };
        let token = tokio_util::sync::CancellationToken::new();
        let error = export_object_mesh_at(
            root,
            &options,
            &|| {
                if token.is_cancelled() {
                    Err(SplatError::Cancelled)
                } else {
                    Ok(())
                }
            },
            // Cancel as soon as the build reports it is done: the build
            // finished, but the publish step must still honour the token.
            &mut |event| {
                if matches!(event, MeshEvent::Built) {
                    token.cancel();
                }
            },
        )
        .unwrap_err();
        assert!(matches!(error, SplatError::Cancelled), "{error}");
        assert!(!root.join("assets/object-01.glb").exists());
        assert!(!root.join("assets/manifest.json").exists());
    }

    #[test]
    fn progress_stages_are_monotonic() {
        let events = [
            MeshEvent::FramesRendering {
                frame_index: 0,
                frame_count: 4,
                frame_name: "a.jpg",
            },
            MeshEvent::FramesRendering {
                frame_index: 3,
                frame_count: 4,
                frame_name: "d.jpg",
            },
            MeshEvent::FramesRendered { frame_count: 4 },
            MeshEvent::Fusing,
            MeshEvent::Fused { voxels_fused: 9 },
            MeshEvent::ExtractingSurface,
            MeshEvent::PostProcessing,
            MeshEvent::Built,
        ];
        let mut last = 0.0_f64;
        let mut last_stage = "";
        for (index, event) in events.iter().enumerate() {
            let progress = MeshProgress::from_event(event, 4);
            assert!(
                progress.progress >= last,
                "{event:?}: {} < {last}",
                progress.progress
            );
            assert!(progress.progress <= 100.0);
            if progress.stage != last_stage {
                last_stage = progress.stage;
            }
            last = progress.progress;
            if index == 0 {
                assert_eq!(progress.frame_index, Some(0));
                assert_eq!(progress.frame_count, 4);
            }
        }
        assert_eq!(last_stage, "publishing");
    }
}
