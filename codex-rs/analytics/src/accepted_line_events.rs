use crate::accepted_lines::fingerprint_hash;
use crate::events::CodexAcceptedLineFingerprintsEventParams;
use crate::events::CodexAcceptedLineFingerprintsEventRequest;
use crate::events::TrackEventRequest;
use crate::facts::AcceptedLineFingerprint;
use crate::facts::CodexAcceptedLineFingerprintsFact;
use codex_git_utils::canonicalize_git_remote_url;
use codex_git_utils::get_git_remote_urls_assume_git_repo;
use std::path::Path;

const ACCEPTED_LINE_FINGERPRINT_EVENT_TARGET_BYTES: usize = 2 * 1024 * 1024;
const ACCEPTED_LINE_FINGERPRINT_EVENT_FIXED_BYTES: usize = 1024;

pub(crate) fn accepted_line_fingerprint_event_requests(
    input: CodexAcceptedLineFingerprintsFact,
) -> Vec<TrackEventRequest> {
    let chunks = accepted_line_fingerprint_chunks(input.line_fingerprints);
    chunks
        .into_iter()
        .enumerate()
        .map(|(index, line_fingerprints)| {
            let is_first_chunk = index == 0;
            TrackEventRequest::AcceptedLineFingerprints(Box::new(
                CodexAcceptedLineFingerprintsEventRequest {
                    event_type: "codex_accepted_line_fingerprints",
                    event_params: CodexAcceptedLineFingerprintsEventParams {
                        event_type: input.event_type,
                        turn_id: input.turn_id.clone(),
                        thread_id: input.thread_id.clone(),
                        product_surface: input.product_surface.clone(),
                        model_slug: input.model_slug.clone(),
                        completed_at: input.completed_at,
                        repo_hash: input.repo_hash.clone(),
                        accepted_added_lines: if is_first_chunk {
                            input.accepted_added_lines
                        } else {
                            0
                        },
                        accepted_deleted_lines: if is_first_chunk {
                            input.accepted_deleted_lines
                        } else {
                            0
                        },
                        line_fingerprints,
                    },
                },
            ))
        })
        .collect()
}

pub async fn accepted_line_repo_hash_for_cwd(cwd: &Path) -> Option<String> {
    let remotes = get_git_remote_urls_assume_git_repo(cwd).await?;
    remotes
        .get("origin")
        .or_else(|| remotes.values().next())
        .map(|remote_url| {
            let canonical_remote_url =
                canonicalize_git_remote_url(remote_url).unwrap_or_else(|| remote_url.to_string());
            fingerprint_hash("repo", &canonical_remote_url)
        })
}

fn accepted_line_fingerprint_chunks(
    line_fingerprints: Vec<AcceptedLineFingerprint>,
) -> Vec<Vec<AcceptedLineFingerprint>> {
    if line_fingerprints.is_empty() {
        return vec![Vec::new()];
    }

    let mut chunks = Vec::new();
    let mut current = Vec::new();
    let mut current_bytes = ACCEPTED_LINE_FINGERPRINT_EVENT_FIXED_BYTES;

    for fingerprint in line_fingerprints {
        let item_bytes = accepted_line_fingerprint_json_bytes(&fingerprint);
        let separator_bytes = usize::from(!current.is_empty());
        if !current.is_empty()
            && current_bytes + separator_bytes + item_bytes
                > ACCEPTED_LINE_FINGERPRINT_EVENT_TARGET_BYTES
        {
            chunks.push(current);
            current = Vec::new();
            current_bytes = ACCEPTED_LINE_FINGERPRINT_EVENT_FIXED_BYTES;
        }
        current_bytes += usize::from(!current.is_empty()) + item_bytes;
        current.push(fingerprint);
    }

    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

fn accepted_line_fingerprint_json_bytes(fingerprint: &AcceptedLineFingerprint) -> usize {
    // {"path_hash":"...","line_hash":"..."} plus one byte of array comma
    // accounted for by the caller when needed.
    32 + fingerprint.path_hash.len() + fingerprint.line_hash.len()
}
