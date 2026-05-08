use std::collections::BTreeSet;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use crate::apply_patch;
use crate::apply_patch::InternalApplyPatchInvocation;
use crate::apply_patch::convert_apply_patch_to_protocol;
use crate::function_tool::FunctionCallError;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::context::ApplyPatchToolOutput;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolOutput;
use crate::tools::context::ToolPayload;
use crate::tools::events::ToolEmitter;
use crate::tools::events::ToolEventCtx;
use crate::tools::handlers::apply_granted_turn_permissions;
use crate::tools::handlers::apply_patch_spec::ApplyPatchToolArgs;
use crate::tools::handlers::apply_patch_spec::create_apply_patch_freeform_tool;
use crate::tools::handlers::apply_patch_spec::create_apply_patch_json_tool;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::resolve_tool_environment;
use crate::tools::hook_names::HookToolName;
use crate::tools::orchestrator::ToolOrchestrator;
use crate::tools::registry::PostToolUsePayload;
use crate::tools::registry::PreToolUsePayload;
use crate::tools::registry::ToolArgumentDiffConsumer;
use crate::tools::registry::ToolHandler;
use crate::tools::registry::ToolKind;
use crate::tools::runtimes::apply_patch::ApplyPatchRequest;
use crate::tools::runtimes::apply_patch::ApplyPatchRuntime;
use crate::tools::sandboxing::ToolCtx;
use codex_apply_patch::ApplyPatchAction;
use codex_apply_patch::ApplyPatchFileChange;
use codex_apply_patch::Hunk;
use codex_apply_patch::ParseOptions;
use codex_apply_patch::StreamingPatchParser;
use codex_exec_server::ExecutorFileSystem;
use codex_features::Feature;
use codex_protocol::models::AdditionalPermissionProfile;
use codex_protocol::models::FileSystemPermissions;
use codex_protocol::openai_models::ApplyPatchToolType;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::FileChange;
use codex_protocol::protocol::PatchApplyUpdatedEvent;
use codex_sandboxing::policy_transforms::effective_file_system_sandbox_policy;
use codex_sandboxing::policy_transforms::merge_permission_profiles;
use codex_sandboxing::policy_transforms::normalize_additional_permissions;
use codex_tools::ToolEnvironmentMode;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use codex_utils_absolute_path::AbsolutePathBuf;

const APPLY_PATCH_ARGUMENT_DIFF_BUFFER_INTERVAL: Duration = Duration::from_millis(500);

pub struct ApplyPatchHandler {
    tool_type: ApplyPatchToolType,
    multi_environment: bool,
}

impl Default for ApplyPatchHandler {
    fn default() -> Self {
        Self {
            tool_type: ApplyPatchToolType::Freeform,
            multi_environment: false,
        }
    }
}

impl ApplyPatchHandler {
    pub(crate) fn new(apply_patch_tool_type: ApplyPatchToolType, multi_environment: bool) -> Self {
        Self {
            tool_type: apply_patch_tool_type,
            multi_environment,
        }
    }
}

#[derive(Default)]
struct ApplyPatchArgumentDiffConsumer {
    parser: StreamingPatchParser,
    last_sent_at: Option<Instant>,
    pending: Option<PatchApplyUpdatedEvent>,
}

impl ToolArgumentDiffConsumer for ApplyPatchArgumentDiffConsumer {
    fn consume_diff(
        &mut self,
        turn: &TurnContext,
        call_id: String,
        diff: &str,
    ) -> Option<EventMsg> {
        if !turn.features.enabled(Feature::ApplyPatchStreamingEvents) {
            return None;
        }
        let allow_environment_id = matches!(
            turn.tools_config.environment_mode,
            ToolEnvironmentMode::Multiple
        );
        self.parser.set_allow_environment_id(allow_environment_id);

        self.push_delta(call_id, diff)
            .map(EventMsg::PatchApplyUpdated)
    }

    fn finish(&mut self) -> Result<Option<EventMsg>, FunctionCallError> {
        self.finish_update_on_complete()
            .map(|event| event.map(EventMsg::PatchApplyUpdated))
    }
}

impl ApplyPatchArgumentDiffConsumer {
    fn push_delta(&mut self, call_id: String, delta: &str) -> Option<PatchApplyUpdatedEvent> {
        let hunks = self.parser.push_delta(delta).ok()?;
        if hunks.is_empty() {
            return None;
        }
        let changes = convert_apply_patch_hunks_to_protocol(&hunks);
        let event = PatchApplyUpdatedEvent { call_id, changes };
        let now = Instant::now();
        match self.last_sent_at {
            Some(last_sent_at)
                if now.duration_since(last_sent_at) < APPLY_PATCH_ARGUMENT_DIFF_BUFFER_INTERVAL =>
            {
                self.pending = Some(event);
                None
            }
            Some(_) | None => {
                self.pending = None;
                self.last_sent_at = Some(now);
                Some(event)
            }
        }
    }

    fn finish_update_on_complete(
        &mut self,
    ) -> Result<Option<PatchApplyUpdatedEvent>, FunctionCallError> {
        self.parser.finish().map_err(|err| {
            FunctionCallError::RespondToModel(format!("failed to parse apply_patch: {err}"))
        })?;

        let event = self.pending.take();
        if event.is_some() {
            self.last_sent_at = Some(Instant::now());
        }
        Ok(event)
    }
}

fn convert_apply_patch_hunks_to_protocol(hunks: &[Hunk]) -> HashMap<PathBuf, FileChange> {
    hunks
        .iter()
        .map(|hunk| {
            let path = hunk_source_path(hunk).to_path_buf();
            let change = match hunk {
                Hunk::AddFile { contents, .. } => FileChange::Add {
                    content: contents.clone(),
                },
                Hunk::DeleteFile { .. } => FileChange::Delete {
                    content: String::new(),
                },
                Hunk::UpdateFile {
                    chunks, move_path, ..
                } => FileChange::Update {
                    unified_diff: format_update_chunks_for_progress(chunks),
                    move_path: move_path.clone(),
                },
            };
            (path, change)
        })
        .collect()
}

fn hunk_source_path(hunk: &Hunk) -> &Path {
    match hunk {
        Hunk::AddFile { path, .. } | Hunk::DeleteFile { path } | Hunk::UpdateFile { path, .. } => {
            path
        }
    }
}

fn format_update_chunks_for_progress(chunks: &[codex_apply_patch::UpdateFileChunk]) -> String {
    let mut unified_diff = String::new();
    for chunk in chunks {
        match &chunk.change_context {
            Some(context) => {
                unified_diff.push_str("@@ ");
                unified_diff.push_str(context);
                unified_diff.push('\n');
            }
            None => {
                unified_diff.push_str("@@");
                unified_diff.push('\n');
            }
        }
        for line in &chunk.old_lines {
            unified_diff.push('-');
            unified_diff.push_str(line);
            unified_diff.push('\n');
        }
        for line in &chunk.new_lines {
            unified_diff.push('+');
            unified_diff.push_str(line);
            unified_diff.push('\n');
        }
        if chunk.is_end_of_file {
            unified_diff.push_str("*** End of File");
            unified_diff.push('\n');
        }
    }
    unified_diff
}

fn file_paths_for_action(action: &ApplyPatchAction) -> Vec<AbsolutePathBuf> {
    let mut keys = Vec::new();
    let cwd = &action.cwd;

    for (path, change) in action.changes() {
        if let Some(key) = to_abs_path(cwd, path) {
            keys.push(key);
        }

        if let ApplyPatchFileChange::Update { move_path, .. } = change
            && let Some(dest) = move_path
            && let Some(key) = to_abs_path(cwd, dest)
        {
            keys.push(key);
        }
    }

    keys
}

fn to_abs_path(cwd: &AbsolutePathBuf, path: &Path) -> Option<AbsolutePathBuf> {
    Some(AbsolutePathBuf::resolve_path_against_base(path, cwd))
}

fn write_permissions_for_paths(
    file_paths: &[AbsolutePathBuf],
    file_system_sandbox_policy: &codex_protocol::permissions::FileSystemSandboxPolicy,
    cwd: &AbsolutePathBuf,
) -> Option<AdditionalPermissionProfile> {
    let write_paths = file_paths
        .iter()
        .map(|path| {
            path.parent()
                .unwrap_or_else(|| path.clone())
                .into_path_buf()
        })
        .filter(|path| {
            !file_system_sandbox_policy.can_write_path_with_cwd(path.as_path(), cwd.as_path())
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(AbsolutePathBuf::from_absolute_path)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;

    let permissions = (!write_paths.is_empty()).then_some(AdditionalPermissionProfile {
        file_system: Some(FileSystemPermissions::from_read_write_roots(
            Some(vec![]),
            Some(write_paths),
        )),
        ..Default::default()
    })?;

    normalize_additional_permissions(permissions).ok()
}

/// Extracts the raw patch text used as the command-shaped hook input for apply_patch.
///
/// The apply_patch tool can arrive as the older JSON/function shape or as a
/// freeform custom tool call. Both represent the same file edit operation, so
/// hooks see the raw patch body in `tool_input.command` either way.
fn apply_patch_hook_tool_input(invocation: &ToolInvocation) -> Option<serde_json::Value> {
    let (command, function_environment_id) = match &invocation.payload {
        ToolPayload::Function { arguments } => {
            let args = parse_arguments::<ApplyPatchToolArgs>(arguments).ok()?;
            Some((args.input, args.environment_id))
        }
        ToolPayload::Custom { input } => Some((input.clone(), None)),
        _ => None,
    }?;

    let parsed_environment_id = codex_apply_patch::parse_patch_with_options(
        &command,
        ParseOptions {
            allow_environment_id: true,
        },
    )
    .ok()
    .and_then(|args| args.environment_id);
    let requested_environment_id = function_environment_id
        .as_deref()
        .or(parsed_environment_id.as_deref())
        .filter(|environment_id| !environment_id.trim().is_empty());
    let selected_environment =
        resolve_tool_environment(invocation.turn.as_ref(), requested_environment_id)
            .ok()
            .flatten();

    let mut tool_input = serde_json::json!({ "command": command });
    if let Some(object) = tool_input.as_object_mut() {
        if let Some(environment) = selected_environment {
            object.insert(
                "environment_id".to_string(),
                serde_json::Value::String(environment.environment_id.clone()),
            );
            object.insert(
                "cwd".to_string(),
                serde_json::json!(environment.cwd.clone()),
            );
        } else if let Some(environment_id) = requested_environment_id {
            object.insert(
                "environment_id".to_string(),
                serde_json::Value::String(environment_id.to_string()),
            );
        }
    }
    Some(tool_input)
}

fn reconcile_environment_id(
    parsed_environment_id: Option<&str>,
    function_environment_id: Option<&str>,
    allow_environment_id: bool,
) -> Result<Option<String>, FunctionCallError> {
    if let Some(environment_id) = function_environment_id
        && environment_id.trim().is_empty()
    {
        return Err(FunctionCallError::RespondToModel(
            "apply_patch environment_id cannot be empty".to_string(),
        ));
    }
    if !allow_environment_id
        && (parsed_environment_id.is_some() || function_environment_id.is_some())
    {
        return Err(FunctionCallError::RespondToModel(
            "apply_patch environment selection is unavailable for this turn".to_string(),
        ));
    }

    match (parsed_environment_id, function_environment_id) {
        (Some(parsed), Some(function)) if parsed != function => {
            Err(FunctionCallError::RespondToModel(format!(
                "apply_patch environment_id mismatch: patch header requested `{parsed}` but tool arguments requested `{function}`"
            )))
        }
        (Some(environment_id), _) | (_, Some(environment_id)) => {
            Ok(Some(environment_id.to_string()))
        }
        (None, None) => Ok(None),
    }
}

fn select_patch_environment<'a>(
    turn: &'a TurnContext,
    requested_environment_id: Option<&str>,
) -> Result<&'a crate::session::turn_context::TurnEnvironment, FunctionCallError> {
    match requested_environment_id {
        Some(environment_id) => turn
            .environments
            .turn_environments
            .iter()
            .find(|environment| environment.environment_id == environment_id)
            .ok_or_else(|| {
                FunctionCallError::RespondToModel(format!(
                    "unknown turn environment id `{environment_id}`"
                ))
            }),
        None => turn.environments.primary().ok_or_else(|| {
            FunctionCallError::RespondToModel(
                "apply_patch is unavailable in this session".to_string(),
            )
        }),
    }
}

async fn effective_patch_permissions(
    session: &Session,
    turn: &TurnContext,
    action: &ApplyPatchAction,
    sandbox_cwd: &AbsolutePathBuf,
) -> (
    Vec<AbsolutePathBuf>,
    crate::tools::handlers::EffectiveAdditionalPermissions,
    codex_protocol::permissions::FileSystemSandboxPolicy,
) {
    let file_paths = file_paths_for_action(action);
    let granted_permissions = merge_permission_profiles(
        session.granted_session_permissions().await.as_ref(),
        session.granted_turn_permissions().await.as_ref(),
    );
    let base_file_system_sandbox_policy = turn.file_system_sandbox_policy();
    let file_system_sandbox_policy = effective_file_system_sandbox_policy(
        &base_file_system_sandbox_policy,
        granted_permissions.as_ref(),
    );
    let effective_additional_permissions = apply_granted_turn_permissions(
        session,
        sandbox_cwd.as_path(),
        crate::sandboxing::SandboxPermissions::UseDefault,
        write_permissions_for_paths(&file_paths, &file_system_sandbox_policy, sandbox_cwd),
    )
    .await;

    (
        file_paths,
        effective_additional_permissions,
        file_system_sandbox_policy,
    )
}

impl ToolHandler for ApplyPatchHandler {
    type Output = ApplyPatchToolOutput;

    fn tool_name(&self) -> ToolName {
        ToolName::plain("apply_patch")
    }

    fn spec(&self) -> Option<ToolSpec> {
        Some(match self.tool_type {
            ApplyPatchToolType::Freeform => {
                create_apply_patch_freeform_tool(self.multi_environment)
            }
            ApplyPatchToolType::Function => create_apply_patch_json_tool(self.multi_environment),
        })
    }

    fn kind(&self) -> ToolKind {
        ToolKind::Function
    }

    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        matches!(
            payload,
            ToolPayload::Function { .. } | ToolPayload::Custom { .. }
        )
    }

    async fn is_mutating(&self, _invocation: &ToolInvocation) -> bool {
        true
    }

    fn create_diff_consumer(&self) -> Option<Box<dyn ToolArgumentDiffConsumer>> {
        Some(Box::<ApplyPatchArgumentDiffConsumer>::default())
    }

    fn pre_tool_use_payload(&self, invocation: &ToolInvocation) -> Option<PreToolUsePayload> {
        apply_patch_hook_tool_input(invocation).map(|tool_input| PreToolUsePayload {
            tool_name: HookToolName::apply_patch(),
            tool_input,
        })
    }

    fn post_tool_use_payload(
        &self,
        invocation: &ToolInvocation,
        result: &Self::Output,
    ) -> Option<PostToolUsePayload> {
        let tool_response =
            result.post_tool_use_response(&invocation.call_id, &invocation.payload)?;
        Some(PostToolUsePayload {
            tool_name: HookToolName::apply_patch(),
            tool_use_id: invocation.call_id.clone(),
            tool_input: apply_patch_hook_tool_input(invocation)?,
            tool_response,
        })
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<Self::Output, FunctionCallError> {
        let ToolInvocation {
            session,
            turn,
            tracker,
            call_id,
            tool_name,
            payload,
            ..
        } = invocation;

        let (patch_input, function_environment_id) = match payload {
            ToolPayload::Function { arguments } => {
                let args: ApplyPatchToolArgs = parse_arguments(&arguments)?;
                (args.input, args.environment_id)
            }
            ToolPayload::Custom { input } => (input, None),
            _ => {
                return Err(FunctionCallError::RespondToModel(
                    "apply_patch handler received unsupported payload".to_string(),
                ));
            }
        };
        let allow_environment_id = matches!(
            turn.tools_config.environment_mode,
            ToolEnvironmentMode::Multiple
        );
        let args = codex_apply_patch::parse_patch_with_options(
            &patch_input,
            ParseOptions {
                allow_environment_id,
            },
        )
        .map_err(|err| {
            FunctionCallError::RespondToModel(format!(
                "apply_patch verification failed: {}",
                codex_apply_patch::ApplyPatchError::from(err)
            ))
        })?;
        let requested_environment_id = reconcile_environment_id(
            args.environment_id.as_deref(),
            function_environment_id.as_deref(),
            allow_environment_id,
        )?;
        let selected_environment =
            select_patch_environment(turn.as_ref(), requested_environment_id.as_deref())?;
        let fs = selected_environment.environment.get_filesystem();
        let sandbox = selected_environment.environment.is_remote().then(|| {
            turn.file_system_sandbox_context_for_cwd(
                selected_environment.cwd.clone(),
                /*additional_permissions*/ None,
            )
        });
        let codex_apply_patch::ApplyPatchArgs {
            patch,
            hunks,
            environment_id: _,
            workdir,
        } = args;
        let effective_cwd = workdir
            .as_ref()
            .map(|dir| selected_environment.cwd.join(Path::new(dir)))
            .unwrap_or_else(|| selected_environment.cwd.clone());
        let mut change_map = HashMap::new();
        for hunk in hunks {
            let path = hunk.resolve_path(&effective_cwd);
            let change = match hunk {
                Hunk::AddFile { contents, .. } => ApplyPatchFileChange::Add { content: contents },
                Hunk::DeleteFile { .. } => {
                    let content =
                        fs.read_file_text(&path, sandbox.as_ref())
                            .await
                            .map_err(|source| {
                                FunctionCallError::RespondToModel(format!(
                                    "apply_patch verification failed: Failed to read {}: {source}",
                                    path.display()
                                ))
                            })?;
                    ApplyPatchFileChange::Delete { content }
                }
                Hunk::UpdateFile {
                    move_path, chunks, ..
                } => {
                    let update = codex_apply_patch::unified_diff_from_chunks(
                        &path,
                        &chunks,
                        fs.as_ref(),
                        sandbox.as_ref(),
                    )
                    .await
                    .map_err(|err| {
                        FunctionCallError::RespondToModel(format!(
                            "apply_patch verification failed: {err}"
                        ))
                    })?;
                    let (unified_diff, new_content) = update.into_parts();
                    ApplyPatchFileChange::Update {
                        unified_diff,
                        move_path: move_path
                            .map(|move_path| effective_cwd.join(move_path).into_path_buf()),
                        new_content,
                    }
                }
            };
            change_map.insert(path.into_path_buf(), change);
        }
        let changes = ApplyPatchAction::new(change_map, patch, effective_cwd);
        let (file_paths, effective_additional_permissions, file_system_sandbox_policy) =
            effective_patch_permissions(session.as_ref(), turn.as_ref(), &changes, &changes.cwd)
                .await;
        match apply_patch::apply_patch(turn.as_ref(), &file_system_sandbox_policy, changes).await {
            InternalApplyPatchInvocation::Output(item) => {
                let content = item?;
                Ok(ApplyPatchToolOutput::from_text(content))
            }
            InternalApplyPatchInvocation::DelegateToRuntime(apply) => {
                let changes = convert_apply_patch_to_protocol(&apply.action);
                let emitter = ToolEmitter::apply_patch(changes.clone(), apply.auto_approved);
                let event_ctx =
                    ToolEventCtx::new(session.as_ref(), turn.as_ref(), &call_id, Some(&tracker));
                emitter.begin(event_ctx).await;

                let req = ApplyPatchRequest {
                    action: apply.action,
                    environment_id: selected_environment.environment_id.clone(),
                    file_paths,
                    changes,
                    exec_approval_requirement: apply.exec_approval_requirement,
                    additional_permissions: effective_additional_permissions.additional_permissions,
                    permissions_preapproved: effective_additional_permissions
                        .permissions_preapproved,
                };

                let mut orchestrator = ToolOrchestrator::new();
                let mut runtime = ApplyPatchRuntime::new();
                let tool_ctx = ToolCtx {
                    session: session.clone(),
                    turn: turn.clone(),
                    call_id: call_id.clone(),
                    tool_name: tool_name.display(),
                };
                let out = orchestrator
                    .run(
                        &mut runtime,
                        &req,
                        &tool_ctx,
                        turn.as_ref(),
                        turn.approval_policy.value(),
                    )
                    .await
                    .map(|result| result.output);
                let event_ctx =
                    ToolEventCtx::new(session.as_ref(), turn.as_ref(), &call_id, Some(&tracker));
                let (out, delta) = match out {
                    Ok(output) => (Ok(output.exec_output), Some(output.delta)),
                    Err(error) => (Err(error), Some(runtime.committed_delta().clone())),
                };
                let content = emitter.finish(event_ctx, out, delta.as_ref()).await?;
                Ok(ApplyPatchToolOutput::from_text(content))
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn intercept_apply_patch(
    command: &[String],
    cwd: &AbsolutePathBuf,
    fs: &dyn ExecutorFileSystem,
    environment_id: &str,
    environment_is_remote: bool,
    session: Arc<Session>,
    turn: Arc<TurnContext>,
    tracker: Option<&SharedTurnDiffTracker>,
    call_id: &str,
    tool_name: &str,
) -> Result<Option<FunctionToolOutput>, FunctionCallError> {
    let sandbox = environment_is_remote
        .then(|| turn.file_system_sandbox_context(/*additional_permissions*/ None));
    match codex_apply_patch::maybe_parse_apply_patch_verified(command, cwd, fs, sandbox.as_ref())
        .await
    {
        codex_apply_patch::MaybeApplyPatchVerified::Body(changes) => {
            session
                .record_model_warning(
                    format!(
                        "apply_patch was requested via {tool_name}. Use the apply_patch tool instead of exec_command."
                    ),
                    turn.as_ref(),
                )
                .await;
            let (approval_keys, effective_additional_permissions, file_system_sandbox_policy) =
                effective_patch_permissions(
                    session.as_ref(),
                    turn.as_ref(),
                    &changes,
                    &changes.cwd,
                )
                .await;
            match apply_patch::apply_patch(turn.as_ref(), &file_system_sandbox_policy, changes)
                .await
            {
                InternalApplyPatchInvocation::Output(item) => {
                    let content = item?;
                    Ok(Some(FunctionToolOutput::from_text(content, Some(true))))
                }
                InternalApplyPatchInvocation::DelegateToRuntime(apply) => {
                    let changes = convert_apply_patch_to_protocol(&apply.action);
                    let emitter = ToolEmitter::apply_patch(changes.clone(), apply.auto_approved);
                    let event_ctx = ToolEventCtx::new(
                        session.as_ref(),
                        turn.as_ref(),
                        call_id,
                        tracker.as_ref().copied(),
                    );
                    emitter.begin(event_ctx).await;

                    let req = ApplyPatchRequest {
                        action: apply.action,
                        environment_id: environment_id.to_string(),
                        file_paths: approval_keys,
                        changes,
                        exec_approval_requirement: apply.exec_approval_requirement,
                        additional_permissions: effective_additional_permissions
                            .additional_permissions,
                        permissions_preapproved: effective_additional_permissions
                            .permissions_preapproved,
                    };

                    let mut orchestrator = ToolOrchestrator::new();
                    let mut runtime = ApplyPatchRuntime::new();
                    let tool_ctx = ToolCtx {
                        session: session.clone(),
                        turn: turn.clone(),
                        call_id: call_id.to_string(),
                        tool_name: tool_name.to_string(),
                    };
                    let out = orchestrator
                        .run(
                            &mut runtime,
                            &req,
                            &tool_ctx,
                            turn.as_ref(),
                            turn.approval_policy.value(),
                        )
                        .await
                        .map(|result| result.output);
                    let (out, delta) = match out {
                        Ok(output) => (Ok(output.exec_output), Some(output.delta)),
                        Err(error) => (Err(error), Some(runtime.committed_delta().clone())),
                    };
                    let event_ctx = ToolEventCtx::new(
                        session.as_ref(),
                        turn.as_ref(),
                        call_id,
                        tracker.as_ref().copied(),
                    );
                    let content = emitter.finish(event_ctx, out, delta.as_ref()).await?;
                    Ok(Some(FunctionToolOutput::from_text(content, Some(true))))
                }
            }
        }
        codex_apply_patch::MaybeApplyPatchVerified::CorrectnessError(parse_error) => {
            Err(FunctionCallError::RespondToModel(format!(
                "apply_patch verification failed: {parse_error}"
            )))
        }
        codex_apply_patch::MaybeApplyPatchVerified::ShellParseError(error) => {
            tracing::trace!("Failed to parse apply_patch input, {error:?}");
            Ok(None)
        }
        codex_apply_patch::MaybeApplyPatchVerified::NotApplyPatch => Ok(None),
    }
}

#[cfg(test)]
#[path = "apply_patch_tests.rs"]
mod tests;
