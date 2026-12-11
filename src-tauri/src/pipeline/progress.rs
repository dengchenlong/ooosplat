use super::PipelineStage;

pub fn stage_progress_range(stage: PipelineStage) -> (f32, f32) {
    use PipelineStage::*;
    match stage {
        Created | ProbingVideo => (0.0, 5.0),
        PlanningFrames => (5.0, 7.0),
        ExtractingFrames => (7.0, 20.0),
        ExtractingFeatures => (20.0, 32.0),
        Matching => (32.0, 45.0),
        Reconstructing => (45.0, 58.0),
        ValidatingReconstruction => (58.0, 60.0),
        Segment => (60.0, 63.0),
        TrainingSplats => (63.0, 98.0),
        Exporting => (98.0, 100.0),
        // Route A (#19) runs after `final.ply` is published, so it reports
        // inside the training band. It starts where TrainingSplats ends and
        // stops just short of 100 so the overall bar stays monotonic and
        // never reads as "complete" before the second side is published.
        DualTrain => (98.0, 99.5),
        Completed => (100.0, 100.0),
        Failed | Cancelled => (0.0, 0.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::PipelineEvent;

    #[test]
    fn maps_stage_progress_to_monotonic_global_ranges() {
        assert_eq!(
            PipelineEvent::mapped(PipelineStage::ExtractingFrames, 0.0, "").progress,
            7.0
        );
        assert_eq!(
            PipelineEvent::mapped(PipelineStage::ExtractingFrames, 1.0, "").progress,
            20.0
        );
        assert_eq!(
            PipelineEvent::mapped(PipelineStage::Segment, 0.0, "").progress,
            60.0
        );
        assert_eq!(
            PipelineEvent::mapped(PipelineStage::Segment, 1.0, "").progress,
            63.0
        );
        assert_eq!(
            PipelineEvent::mapped(PipelineStage::TrainingSplats, 0.5, "").progress,
            80.5
        );
        assert_eq!(
            PipelineEvent::mapped(PipelineStage::Failed, 1.0, "").progress,
            0.0
        );
        assert_eq!(
            PipelineEvent::mapped(PipelineStage::Cancelled, 1.0, "").progress,
            0.0
        );
    }

    #[test]
    fn dual_train_reports_after_training_without_reverting_the_existing_ranges() {
        // Route A starts once the training band ends and stops short of 100,
        // so the bar never claims completion before the second side lands.
        assert_eq!(
            PipelineEvent::mapped(PipelineStage::DualTrain, 0.0, "").progress,
            98.0
        );
        assert_eq!(
            PipelineEvent::mapped(PipelineStage::DualTrain, 0.5, "").progress,
            98.75
        );
        assert_eq!(
            PipelineEvent::mapped(PipelineStage::DualTrain, 1.0, "").progress,
            99.5
        );
        // The historical numbers the single-run path asserts stay untouched.
        assert_eq!(
            PipelineEvent::mapped(PipelineStage::TrainingSplats, 0.5, "").progress,
            80.5
        );
        assert_eq!(
            PipelineEvent::mapped(PipelineStage::Exporting, 1.0, "").progress,
            100.0
        );
    }
}
