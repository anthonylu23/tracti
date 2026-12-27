use tracti_model::{
    ApiError,
    api::ApiResult,
    jobs::{AttemptState, JobState},
};

pub fn attempt_transition(from: AttemptState, to: AttemptState) -> ApiResult<AttemptState> {
    use AttemptState::*;
    match (from, to) {
        (Dispatching | CancelRequested, NotSent)
        | (Dispatching | Uncertain, Running)
        | (Dispatching | Running | CancelRequested, Uncertain)
        | (Dispatching | Running | Uncertain, Succeeded | Failed | CancelRequested)
        | (Uncertain, ManuallyLost | ForcedLost)
        | (CancelRequested, Cancelled) => Ok(to),
        _ => Err(ApiError::invalid(format!(
            "illegal attempt transition {from:?} to {to:?}"
        ))),
    }
}

pub fn job_transition(from: JobState, to: JobState) -> ApiResult<JobState> {
    use JobState::*;
    match (from, to) {
        (Queued, Dispatching | Cancelled)
        | (Dispatching, Queued)
        | (Dispatching | Uncertain, Running)
        | (Uncertain | CancelRequested, ManuallyLost | ForcedLost)
        | (Dispatching | Running, Uncertain)
        | (Dispatching | Running | Uncertain, Succeeded | Failed | CancelRequested)
        | (CancelRequested, Cancelled) => Ok(to),
        _ => Err(ApiError::invalid(format!(
            "illegal job transition {from:?} to {to:?}"
        ))),
    }
}

pub(crate) fn terminal(state: JobState) -> bool {
    matches!(
        state,
        JobState::Succeeded
            | JobState::Failed
            | JobState::Cancelled
            | JobState::ManuallyLost
            | JobState::ForcedLost
    )
}
