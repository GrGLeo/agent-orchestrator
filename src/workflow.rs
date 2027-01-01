use std::fmt;

use serde::Serialize;

pub const TASK_STATUSES: &[&str] = &[
    "open",
    "assigned",
    "in_progress",
    "implemented",
    "in_review",
    "done",
    "blocked",
];

pub mod origin {
    pub const CLI: &str = "cli";
    pub const MCP: &str = "mcp";
    pub const SUPERVISOR: &str = "supervisor";
    pub const WATCH: &str = "watch";
    pub const WORKER: &str = "worker";
    pub const POLL: &str = "poll";
    pub const LEGACY: &str = "legacy";
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContractError {
    pub code: &'static str,
    pub message: Box<str>,
    pub actor: Box<str>,
    pub task_id: Option<i64>,
    pub current: Option<Box<str>>,
    pub requested: Option<Box<str>>,
}

impl ContractError {
    pub fn new(
        code: &'static str,
        message: impl Into<String>,
        actor: &str,
        task_id: Option<i64>,
        current: Option<&str>,
        requested: Option<&str>,
    ) -> Self {
        let message = message.into();
        Self {
            code,
            message: message.into_boxed_str(),
            actor: actor.into(),
            task_id,
            current: current.map(Into::into),
            requested: requested.map(Into::into),
        }
    }
}

impl fmt::Display for ContractError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "contract violation [{}]: {}", self.code, self.message)?;
        write!(f, " (actor: {}", self.actor)?;
        if let Some(task_id) = self.task_id {
            write!(f, ", task: {task_id}")?;
        }
        if let Some(current) = &self.current {
            write!(f, ", current: {current}")?;
        }
        if let Some(requested) = &self.requested {
            write!(f, ", requested: {requested}")?;
        }
        write!(f, ")")
    }
}

impl std::error::Error for ContractError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransitionAction {
    Assign,
    SetStatus,
    RequestReview,
    Requeue,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransitionDecision {
    Noop,
    Allowed,
    Forced,
}

#[derive(Clone, Copy)]
pub struct TransitionContext<'a> {
    pub actor: &'a str,
    pub actor_role: &'a str,
    pub task_id: i64,
    pub action: TransitionAction,
    pub assignee_matches: bool,
    pub reviewer_matches: bool,
    pub verdict_message_id: Option<i64>,
    pub force: bool,
    pub reason: Option<&'a str>,
}

impl<'a> TransitionContext<'a> {
    fn error(
        &self,
        code: &'static str,
        message: impl Into<String>,
        from: &str,
        to: &str,
    ) -> ContractError {
        ContractError::new(
            code,
            message,
            self.actor,
            Some(self.task_id),
            Some(from),
            Some(to),
        )
    }
}

pub fn validate_status(status: &str) -> Result<(), ContractError> {
    if TASK_STATUSES.contains(&status) {
        return Ok(());
    }
    Err(ContractError::new(
        "invalid_status",
        format!("invalid status '{status}'; expected one of {TASK_STATUSES:?}"),
        "unknown",
        None,
        None,
        Some(status),
    ))
}

pub fn allowed_transition(from: &str, to: &str) -> bool {
    matches!(
        (from, to),
        ("open", "assigned")
            | ("open", "in_progress")
            | ("open", "blocked")
            | ("assigned", "in_progress")
            | ("assigned", "implemented")
            | ("assigned", "open")
            | ("assigned", "blocked")
            | ("in_progress", "implemented")
            | ("in_progress", "open")
            | ("in_progress", "blocked")
            | ("implemented", "in_review")
            | ("implemented", "in_progress")
            | ("implemented", "blocked")
            | ("in_review", "done")
            | ("in_review", "in_progress")
            | ("in_review", "blocked")
            | ("blocked", "open")
            | ("blocked", "assigned")
            | ("blocked", "in_progress")
    )
}

fn developer_allowed(from: &str, to: &str, assignee_matches: bool) -> bool {
    assignee_matches
        && matches!(
            (from, to),
            ("assigned", "in_progress")
                | ("blocked", "in_progress")
                | ("assigned", "implemented")
                | ("in_progress", "implemented")
                | ("implemented", "in_progress")
                | ("assigned", "blocked")
                | ("in_progress", "blocked")
                | ("implemented", "blocked")
        )
}

fn role_allowed(from: &str, to: &str, context: &TransitionContext<'_>) -> bool {
    match context.actor_role {
        "orchestrator" => match context.action {
            TransitionAction::Assign => {
                matches!((from, to), ("open", "assigned") | ("blocked", "assigned"))
            }
            TransitionAction::RequestReview => from == "implemented" && to == "in_review",
            TransitionAction::Requeue => {
                to == "open" && matches!(from, "assigned" | "in_progress" | "blocked")
            }
            TransitionAction::SetStatus => {
                to != "assigned" && to != "in_review" && to != "done" && from != "done"
            }
        },
        "developer" => {
            context.action == TransitionAction::SetStatus
                && developer_allowed(from, to, context.assignee_matches)
        }
        "reviewer" => {
            context.action == TransitionAction::SetStatus
                && context.reviewer_matches
                && from == "in_review"
                && matches!(to, "done" | "in_progress" | "blocked")
                && context.verdict_message_id.is_some()
        }
        _ => false,
    }
}

pub fn check_transition(
    from: &str,
    to: &str,
    context: &TransitionContext<'_>,
) -> Result<TransitionDecision, ContractError> {
    validate_status(to).map_err(|mut error| {
        error.actor = context.actor.into();
        error.task_id = Some(context.task_id);
        error.current = Some(from.into());
        error
    })?;
    if context.force && context.reason.map(str::trim).unwrap_or("").is_empty() {
        return Err(context.error(
            "force_reason_required",
            "--force requires a non-empty --reason",
            from,
            to,
        ));
    }
    if !context.force && context.reason.is_some() && to != "blocked" {
        return Err(context.error(
            "reason_requires_force",
            "--reason requires --force, except when recording a blocked reason",
            from,
            to,
        ));
    }
    if from == to {
        return Ok(TransitionDecision::Noop);
    }
    if from == "open" && to == "implemented" {
        return Err(context.error(
            "invalid_transition",
            "open -> implemented is forbidden; assign or start the task first",
            from,
            to,
        ));
    }
    if to == "assigned" && context.action != TransitionAction::Assign {
        return Err(context.error(
            "assignment_required",
            "assigned status requires the shared assignment path",
            from,
            to,
        ));
    }
    if to == "in_review" && context.action != TransitionAction::RequestReview {
        return Err(context.error(
            "review_request_required",
            "in_review requires request_review from implemented",
            from,
            to,
        ));
    }
    if context.action == TransitionAction::RequestReview && from != "implemented" {
        return Err(context.error(
            "invalid_transition",
            "request_review requires implemented status",
            from,
            to,
        ));
    }
    if context.action == TransitionAction::Assign && from == "done" {
        return Err(context.error(
            "invalid_transition",
            "done tasks must be reopened before assignment",
            from,
            to,
        ));
    }
    if context.actor_role == "reviewer"
        && context.action == TransitionAction::SetStatus
        && from == "in_review"
        && matches!(to, "done" | "in_progress" | "blocked")
        && context.verdict_message_id.is_none()
    {
        return Err(context.error(
            "review_verdict_required",
            "reviewer transitions require a review.verdict message from the reviewer",
            from,
            to,
        ));
    }

    let normal = allowed_transition(from, to);
    let authorized = role_allowed(from, to, context);
    if normal && authorized && !context.force {
        return Ok(TransitionDecision::Allowed);
    }
    if context.force {
        if context.actor_role != "orchestrator" {
            return Err(context.error(
                "force_requires_orchestrator",
                "only the orchestrator may force an exceptional transition",
                from,
                to,
            ));
        }
        return Ok(TransitionDecision::Forced);
    }
    if !normal {
        return Err(context.error(
            "invalid_transition",
            format!("transition {from} -> {to} is not allowed; use --force with --reason for an exceptional transition"),
            from,
            to,
        ));
    }
    Err(context.error(
        "role_forbidden",
        format!(
            "role '{}' may not perform {from} -> {to} with {:?}",
            context.actor_role, context.action
        ),
        from,
        to,
    ))
}

pub fn task_notification_recipient(actor: &str) -> Option<&'static str> {
    match actor {
        "orchestrator" | "watch" => None,
        _ => Some("orchestrator"),
    }
}

pub fn message_notification_recipients(
    message_type: &str,
    from_agent: &str,
    to_agent: &str,
) -> Vec<String> {
    if to_agent.is_empty() || from_agent == to_agent {
        return Vec::new();
    }
    if message_type == "result" && to_agent == "orchestrator" {
        return Vec::new();
    }
    let mut recipients = vec![to_agent.to_string()];
    if message_type == "review.verdict"
        && to_agent != "orchestrator"
        && from_agent != "orchestrator"
    {
        recipients.push("orchestrator".into());
    }
    recipients
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context<'a>(role: &'a str, action: TransitionAction) -> TransitionContext<'a> {
        TransitionContext {
            actor: "actor-1",
            actor_role: role,
            task_id: 7,
            action,
            assignee_matches: true,
            reviewer_matches: true,
            verdict_message_id: Some(11),
            force: false,
            reason: None,
        }
    }

    #[test]
    fn transition_table_matches_the_adr() {
        let allowed = [
            ("open", "assigned"),
            ("open", "in_progress"),
            ("open", "blocked"),
            ("assigned", "in_progress"),
            ("assigned", "implemented"),
            ("assigned", "open"),
            ("assigned", "blocked"),
            ("in_progress", "implemented"),
            ("in_progress", "open"),
            ("in_progress", "blocked"),
            ("implemented", "in_review"),
            ("implemented", "in_progress"),
            ("implemented", "blocked"),
            ("in_review", "done"),
            ("in_review", "in_progress"),
            ("in_review", "blocked"),
            ("blocked", "open"),
            ("blocked", "assigned"),
            ("blocked", "in_progress"),
        ];
        for from in TASK_STATUSES {
            for to in TASK_STATUSES {
                assert_eq!(
                    allowed_transition(from, to),
                    allowed.contains(&(from, to)),
                    "unexpected transition result for {from} -> {to}"
                );
            }
        }
    }

    #[test]
    fn non_bypassable_rules_reject_even_forced_orchestrator_changes() {
        for (from, to, action) in [
            ("open", "implemented", TransitionAction::SetStatus),
            ("open", "assigned", TransitionAction::SetStatus),
            ("open", "in_review", TransitionAction::RequestReview),
            ("implemented", "in_review", TransitionAction::SetStatus),
            ("done", "assigned", TransitionAction::Assign),
        ] {
            let mut ctx = context("orchestrator", action);
            ctx.force = true;
            ctx.reason = Some("audit me");
            assert!(
                check_transition(from, to, &ctx).is_err(),
                "{from} -> {to} with {action:?} should be rejected"
            );
        }
    }

    #[test]
    fn developer_and_reviewer_authority_is_enforced() {
        let developer = context("developer", TransitionAction::SetStatus);
        assert_eq!(
            check_transition("assigned", "implemented", &developer).unwrap(),
            TransitionDecision::Allowed
        );
        assert_eq!(
            check_transition("in_review", "done", &developer)
                .unwrap_err()
                .code,
            "role_forbidden"
        );

        let mut forced_developer = context("developer", TransitionAction::SetStatus);
        forced_developer.force = true;
        forced_developer.reason = Some("self approval");
        assert_eq!(
            check_transition("in_review", "done", &forced_developer)
                .unwrap_err()
                .code,
            "force_requires_orchestrator"
        );

        let mut reviewer = context("reviewer", TransitionAction::SetStatus);
        reviewer.verdict_message_id = None;
        assert_eq!(
            check_transition("in_review", "done", &reviewer)
                .unwrap_err()
                .code,
            "review_verdict_required"
        );
        reviewer.verdict_message_id = Some(12);
        assert_eq!(
            check_transition("in_review", "done", &reviewer).unwrap(),
            TransitionDecision::Allowed
        );
    }

    #[test]
    fn force_is_audited_and_repeat_status_is_a_noop() {
        let mut orchestrator = context("orchestrator", TransitionAction::SetStatus);
        orchestrator.force = true;
        assert_eq!(
            check_transition("done", "in_progress", &orchestrator)
                .unwrap_err()
                .code,
            "force_reason_required"
        );
        orchestrator.reason = Some("reopen rejected work");
        assert_eq!(
            check_transition("done", "in_progress", &orchestrator).unwrap(),
            TransitionDecision::Forced
        );
        assert_eq!(
            check_transition("done", "done", &orchestrator).unwrap(),
            TransitionDecision::Noop
        );
    }

    #[test]
    fn blocked_reason_is_allowed_without_force() {
        let mut ctx = context("orchestrator", TransitionAction::SetStatus);
        ctx.reason = Some("Waiting for credentials");
        assert_eq!(
            check_transition("assigned", "blocked", &ctx).unwrap(),
            TransitionDecision::Allowed
        );
        assert_eq!(
            check_transition("assigned", "in_progress", &ctx)
                .unwrap_err()
                .code,
            "reason_requires_force"
        );
    }

    #[test]
    fn notification_recipients_exclude_senders_and_route_verdicts() {
        assert_eq!(task_notification_recipient("orchestrator"), None);
        assert_eq!(task_notification_recipient("dev-1"), Some("orchestrator"));
        assert!(message_notification_recipients("question", "dev-1", "dev-1").is_empty());
        assert!(message_notification_recipients("result", "dev-1", "orchestrator").is_empty());
        assert_eq!(
            message_notification_recipients("review.verdict", "rev-1", "dev-1"),
            vec!["dev-1".to_string(), "orchestrator".to_string()]
        );
        assert_eq!(
            message_notification_recipients("review.verdict", "orchestrator", "dev-1"),
            vec!["dev-1".to_string()]
        );
    }
}
