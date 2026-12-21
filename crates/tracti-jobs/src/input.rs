use sha2::{Digest, Sha256};
use tracti_model::{ApiError, api::ApiResult, jobs::*};

pub fn decode_yaml(input: &str) -> ApiResult<JobSpec> {
    if input.len() > MAX_FRAME_BYTES {
        return Err(ApiError::invalid("job file too large"));
    }
    serde_yaml_ng::from_str(input).map_err(yaml_error)
}

pub fn parse_yaml(input: &str) -> ApiResult<JobSpec> {
    let mut spec = decode_yaml(input)?;
    spec.validate()?;
    spec.resources.shm = Some(spec.resources.shm_bytes());
    Ok(spec)
}

// Serde diagnostics may quote an offending value. Retain only field paths
// and locations, including the leaf for unknown/missing/duplicate fields.
fn yaml_error(error: serde_yaml_ng::Error) -> ApiError {
    let text = error.to_string();
    let (path, detail) = text.split_once(": ").unwrap_or(("", &text));
    let mut field = if path
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "_.[]".contains(c))
    {
        path.to_owned()
    } else {
        String::new()
    };
    if field.starts_with("env.") && detail.starts_with("credential detected, use secrets") {
        return ApiError::invalid(format!("{field}: credential detected, use secrets"));
    }
    if field.starts_with("env.") {
        field.truncate(3);
    }
    for prefix in ["unknown field `", "missing field `", "duplicate field `"] {
        if let Some((key, _)) = detail.strip_prefix(prefix).and_then(|d| d.split_once('`'))
            && valid_name(key)
        {
            if !field.is_empty() {
                field.push('.');
            }
            field.push_str(key);
        }
    }
    if field.is_empty() {
        field.push_str("job");
    }
    let location = error
        .location()
        .map(|l| format!(" at line {}, column {}", l.line(), l.column()))
        .unwrap_or_default();
    ApiError::invalid(format!("{field}: invalid YAML or field{location}"))
}

pub(crate) fn sha256(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

pub(crate) fn valid_digest(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

pub(crate) fn digest(spec: &JobSpec, artifact: &Option<SourceArtifact>) -> ApiResult<String> {
    // Struct field order and the sorted environment map define v1 canonical JSON.
    let bytes = serde_json::to_vec(&(spec, artifact)).map_err(ApiError::internal)?;
    if bytes.len() > MAX_FRAME_BYTES / 2 {
        return Err(ApiError::invalid("resolved job too large"));
    }
    Ok(sha256(&bytes))
}

pub fn resolve(request: &SubmitJob) -> ApiResult<ResolvedJob> {
    let mut spec = request.spec.clone();
    let context = &request.context;
    if context.submitter.trim().is_empty() || context.machine.trim().is_empty() {
        return Err(ApiError::invalid(
            "context.submitter and context.machine required",
        ));
    }
    spec.project.get_or_insert_with(|| context.project.clone());
    spec.tags.extend(context.tags.clone());
    spec.validate()?;
    spec.resources.shm = Some(spec.resources.shm_bytes());
    for set in [
        &mut spec.tags,
        &mut spec.placement.nodes,
        &mut spec.source.include,
    ] {
        set.sort();
        set.dedup();
    }
    spec.secrets.sort();
    spec.volumes.sort_by(|a, b| a.target.cmp(&b.target));
    let artifact = request.artifact.clone();
    match (spec.source.mode, &artifact) {
        (SourceMode::None, None) => {}
        (SourceMode::None, Some(_)) => return Err(ApiError::invalid("artifact: source disabled")),
        (_, None) => return Err(ApiError::invalid("artifact: snapshot required")),
        (mode, Some(a)) => {
            if !valid_digest(&a.sha256) {
                return Err(ApiError::invalid(
                    "artifact.sha256: expected lowercase SHA-256",
                ));
            }
            if a.git_commit.trim().is_empty() {
                return Err(ApiError::invalid("artifact.git_commit: required"));
            }
            if mode == SourceMode::Head && a.dirty {
                return Err(ApiError::invalid("artifact.dirty: head must be clean"));
            }
        }
    }
    Ok(ResolvedJob {
        digest: digest(&spec, &artifact)?,
        spec,
        artifact,
    })
}
