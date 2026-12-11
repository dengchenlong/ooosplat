# Issue #19 进度

## 2026-12-11 状态（读代码/设计阶段）

- worktree 干净，HEAD ce17320。未在别处编辑，无丢失改动。
- 已读：issue #19 正文 + 2026-12-09 design note（用户已回「继续」，Q1/Q2 拍板）、技能 SKILL.md 与 objmesh-mesh-notes/object-split-acceptance（§三点七/三点九）、`pipeline/{state,progress,event,brush_dual,brush_datasets}.rs`、`reconstruction/assets.rs`、`bin/objmesh_dual.rs`、`project/metadata.rs`、`splat_transform::export_instance_assets` 与 `runner.rs` 关键段。

## 设计判断（待实现）

1. **阶段与顺序**：新增 `PipelineStage::DualTrain`。它排在单次训练发布之后：`Segment → TrainingSplats → Exporting(发布 final.ply) → DualTrain(可选) → Completed`。理由：资产 manifest 的 `source` 块要求 `final.ply` 已存在且能算 sha256（`assets::source_from_final_ply`），双训练产物是**额外**的 object/background 资产，不派生自 final.ply，但登记时必须引用它。默认单次训练路径不加 DualTrain 迁移即完全不变（`Exporting → Completed` 保留）。
2. **显式触发**：`PipelineRunner` 加 `dual_training: Option<DualTrainingOptions>`（builder 方法），默认 `None`；`None` 时行为与现在逐字节一致。CLI `splatstudio generate` 加 `--dual-train [--dual-train-alpha-mode masked|transparent]` 作为无需 UI 的触发路径（不占 UI 票范围）。
3. **进度**：DualTrain 全局区间用 (63.0, 98.0)，与 TrainingSplats 相同区间但在其后执行，单调性仍成立；`progress.rs` 既有断言数字不动，另加 DualTrain 断言。UI 文案用现有 `substage` 字段：`substage="object"` / `"background"` + `current/total`（1/2、2/2）+ `stage_progress`（object 0–0.5、background 0.5–1.0 折算整阶段），**不新增不可达字段**。前端 `useProgressMessage` 加两个 substage 分支（`训练物体层 (1/2)` / `训练背景层 (2/2)`），英文同步。
4. **资产**：两产物先写 `work/dual/<side>/` 临时文件 → `inspect_gaussian_ply` → sha256 → publish 到 `assets/object-01.ply` / `assets/background.ply` → `upsert_asset_entries`（key `(object,1,ply)` / `(background,0,ply)`）。`final.ply` 只读。
5. **续跑**：`PipelineStateFile` 加 `dual_train: DualTrainCheckpoint { object_complete, background_complete, alpha_mode, ... }`（`serde(default)`）。重跑只补未完 phase，object 失败即停。
6. **mask 缺失**：进入 DualTrain 前先确认 `work/masks/` 存在且至少有一张与帧 stem 对应的 png，否则立即报错（在 Brush 启动前失败）。

## 下一步

- TDD：state 单测 → progress 单测 → checkpoint serde 单测 → runner `run_dual_train_stage` 单测（续跑只补未完、alpha 默认 None、masks 空报错）→ 实现 → CLI flag → cargo test。

## 2026-12-11 收尾状态（约 60 分钟时）

- 已改（未提交）：`pipeline/state.rs`（DualTrain + 迁移）、`pipeline/progress.rs`（DualTrain 98.0..99.5）、`pipeline/runner.rs`（DualTrainingOptions、with_dual_training、run_dual_train_stage/train_dual_job/publish_dual_assets、substage=object/background、dual_side 进度折算、run_project 在发布 final.ply 后接 DualTrain、count_sidecar_masks、test seam dual_job_runner + 3 个单测）、`project/metadata.rs`（DualTrainCheckpoint + 单测）、`project/mod.rs`、`reconstruction/assets.rs`（publish_trained_ply + 2 单测）、`failure.rs`、`telemetry/{event,mod}.rs`、`pipeline/effectiveness.rs`。
- 测试：`cargo test --lib dual_train` 5/7 过；2 个 runner 集成测试 FAILED，原因是 Windows 上发布临时文件时被占用（Io os error 32），疑似 `assets/` 目录里 `.ply.tmp` 复制/rename 与 inspector 句柄冲突，需修 publish_trained_ply 复制方式。
- 未做：CLI `--dual-train` flag、前端 substage 文案、全量 cargo test、真实工程跑。
