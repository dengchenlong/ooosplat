use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PipelineStage {
    Created,
    ProbingVideo,
    PlanningFrames,
    ExtractingFrames,
    ExtractingFeatures,
    Matching,
    Reconstructing,
    ValidatingReconstruction,
    Segment,
    TrainingSplats,
    Exporting,
    /// Route-A dual training (issue #19). Runs *after* `final.ply` is
    /// published: it only adds `assets/object-01.ply` and
    /// `assets/background.ply`, it never touches the training output.
    DualTrain,
    Completed,
    Failed,
    Cancelled,
}

impl PipelineStage {
    pub fn can_transition_to(self, next: Self) -> bool {
        use PipelineStage::*;
        if matches!(next, Failed | Cancelled) && !matches!(self, Completed | Failed | Cancelled) {
            return true;
        }
        matches!(
            (self, next),
            (Created, ProbingVideo)
                | (ProbingVideo, PlanningFrames)
                | (PlanningFrames, ExtractingFrames)
                | (ExtractingFrames, ExtractingFeatures)
                | (ExtractingFeatures, Matching)
                | (Matching, Reconstructing)
                | (Reconstructing, ValidatingReconstruction)
                | (ValidatingReconstruction, Segment)
                | (Segment, TrainingSplats)
                | (TrainingSplats, Exporting)
                | (Exporting, Completed)
                // Route A (#19) is an opt-in stage between publishing
                // `final.ply` and completion. The direct
                // `Exporting -> Completed` edge above stays, so every
                // single-training run keeps its existing path unchanged.
                | (Exporting, DualTrain)
                | (DualTrain, Completed)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::PipelineStage::*;

    #[test]
    fn allows_only_forward_pipeline_transitions() {
        assert!(Created.can_transition_to(ProbingVideo));
        assert!(Matching.can_transition_to(Reconstructing));
        assert!(ValidatingReconstruction.can_transition_to(Segment));
        assert!(Segment.can_transition_to(TrainingSplats));
        assert!(!Segment.can_transition_to(Reconstructing));
        assert!(Segment.can_transition_to(Failed));
        assert!(TrainingSplats.can_transition_to(Failed));
        assert!(!Matching.can_transition_to(PlanningFrames));
        assert!(!Completed.can_transition_to(Failed));
    }

    #[test]
    fn dual_train_is_reachable_only_after_publishing_and_keeps_the_single_run_path() {
        // The default single-training path must stay `Exporting -> Completed`.
        assert!(Exporting.can_transition_to(Completed));
        // Opt-in route A runs after the publish step, never before training.
        assert!(Exporting.can_transition_to(DualTrain));
        assert!(DualTrain.can_transition_to(Completed));
        assert!(!TrainingSplats.can_transition_to(DualTrain));
        assert!(!Segment.can_transition_to(DualTrain));
        assert!(!DualTrain.can_transition_to(Exporting));
        assert!(!DualTrain.can_transition_to(TrainingSplats));
        // Terminal and failure edges stay available from the new stage.
        assert!(DualTrain.can_transition_to(Failed));
        assert!(DualTrain.can_transition_to(Cancelled));
        assert!(!Completed.can_transition_to(DualTrain));
    }
}
