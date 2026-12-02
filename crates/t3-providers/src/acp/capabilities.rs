//! `AcpProviderCapabilitiesV2` (`packages/provider-acp/src/server/adapter.ts:954-1048`).

use crate::capabilities::*;

/// The ACP base set; flavours override fields with struct-update syntax.
pub const ACP_BASE: ProviderCapabilities = ProviderCapabilities {
    sessions: SessionCapabilities {
        supports_multiple_provider_threads_per_session: false,
        supports_model_switch_in_session: false,
        supports_provider_switching_via_handoff: true,
        supports_runtime_mode_switch_in_session: false,
        pending_requests_survive_restart: false,
    },
    threads: ThreadCapabilities {
        can_create_empty_thread: true,
        can_read_thread_snapshot: false,
        // Off until the server can replay the kept history into a fresh session (T3 does: the
        // next turn after a rollback carries a handoff).
        can_rollback_thread: false,
        can_fork_thread: false,
        can_fork_from_turn: false,
        can_fork_from_subagent_thread: false,
        exposes_native_thread_id: true,
    },
    turns: TurnCapabilities {
        exposes_native_turn_id: false,
        emits_turn_started: true,
        emits_turn_completed: true,
        supports_interrupt: true,
        supports_native_resume: false,
        supports_active_steering: false,
        supports_steering_by_interrupt_restart: true,
        supports_queued_messages: true,
        terminal_status_quality: RefStrength::Strong,
    },
    streaming: StreamingCapabilities {
        streams_assistant_text: true,
        streams_reasoning: true,
        streams_tool_output: true,
        streams_plan_text: false,
        emits_message_completed: true,
    },
    tools: ToolCapabilities {
        exposes_tool_item_ids: true,
        emits_tool_started: true,
        emits_tool_completed: true,
        emits_tool_output: true,
        supports_mcp_tools: false,
        supports_dynamic_tool_callbacks: false,
    },
    approvals: ApprovalCapabilities {
        supports_command_approval: true,
        supports_file_read_approval: true,
        supports_file_change_approval: true,
        supports_apply_patch_approval: false,
        approvals_have_native_request_ids: false,
        approval_callbacks_are_live_only: true,
        approvals_can_originate_from_subagents: false,
    },
    planning: PlanningCapabilities {
        emits_plan_updated: true,
        emits_todo_list: true,
        emits_proposed_plan: false,
        supports_structured_questions: true,
        plan_deltas_have_item_ids: false,
    },
    subagents: SubagentCapabilities {
        supports_subagents: false,
        exposes_subagent_thread_ids: false,
        emits_subagent_lifecycle: false,
        can_wait_for_subagents: false,
        can_close_subagents: false,
        can_fork_subagent_thread: false,
    },
    context: ContextCapabilities {
        accepts_system_context: false,
        accepts_developer_context: false,
        accepts_synthetic_user_context: true,
        can_generate_summaries: true,
        can_consume_handoff_summaries: true,
        supports_delta_handoff: true,
        supports_full_thread_handoff: true,
        max_recommended_handoff_chars: None,
    },
    checkpointing: CheckpointCapabilities {
        app_can_checkpoint_filesystem: true,
        supports_nested_checkpoint_scopes: true,
        // ACP lacks truncation; rollback starts a fresh agent session and the next turn
        // replays the kept history.
        provider_can_rollback_conversation: false,
        provider_rollback_returns_snapshot: true,
        provider_can_read_conversation_snapshot: false,
    },
    identity: IdentityCapabilities {
        native_thread_ids: RefStrength::Strong,
        native_turn_ids: RefStrength::Weak,
        native_item_ids: RefStrength::Weak,
        native_request_ids: RefStrength::Weak,
    },
    runtime_policy: RuntimePolicyCapabilities {
        enforcement: PolicyEnforcement::ClientBoundary,
    },
};

pub static ACP_CAPABILITIES: ProviderCapabilities = ACP_BASE;
