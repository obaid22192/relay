use std::collections::HashSet;

use rly_core::{
    estimate_handoff_brief_tokens, estimate_tokens, new_ulid, HandoffBrief, HandoffRequest, Result,
    RlyError, MAX_HANDOFF_BRIEF_TOKENS,
};

/// Clean, trim, and deduplicate string entries while preserving deterministic order.
fn clean_dedup(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        let trimmed = item.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
        }
    }
    out
}

/// Deterministically truncate `text` so `estimate_tokens(&result) <= max_tokens`.
fn truncate_to_tokens(text: &str, max_tokens: usize) -> String {
    if max_tokens == 0 {
        return String::new();
    }
    if estimate_tokens(text) <= max_tokens {
        return text.to_string();
    }
    // `estimate_tokens` uses `chars().count().div_ceil(4)`, so `max_tokens * 4` chars fits.
    let max_chars = max_tokens * 4;
    if max_chars <= 3 {
        return text.chars().take(max_chars).collect();
    }
    let prefix: String = text.chars().take(max_chars - 3).collect();
    format!("{}...", prefix.trim_end())
}

/// Shrink a list of items to bring `brief` within `MAX_HANDOFF_BRIEF_TOKENS`.
/// When `drop_oldest` is true, drops from index 0 first (preserving most recent entries);
/// otherwise drops from the end first (preserving highest-priority early entries).
fn shrink_list_to_budget(
    brief: &mut HandoffBrief,
    selector: fn(&mut HandoffBrief) -> &mut Vec<String>,
    drop_oldest: bool,
) {
    while estimate_handoff_brief_tokens(brief) > MAX_HANDOFF_BRIEF_TOKENS {
        let excess = estimate_handoff_brief_tokens(brief) - MAX_HANDOFF_BRIEF_TOKENS;
        let list = selector(brief);
        if list.is_empty() {
            break;
        }

        if list.len() > 1 {
            if drop_oldest {
                list.remove(0);
            } else {
                list.pop();
            }
            continue;
        }

        // Only 1 element left: try truncating it to fit before dropping it completely.
        let current_tokens = estimate_tokens(&list[0]);
        if current_tokens > excess + 2 {
            let target = current_tokens - excess;
            list[0] = truncate_to_tokens(&list[0], target);
        } else {
            list.clear();
        }
    }
}

/// Compile a deterministic, schema-valid `HandoffBrief` bounded by `MAX_HANDOFF_BRIEF_TOKENS`
/// (4,000 tokens), prioritizing `pinned_objective` and `#team-decisions` (`pinned_decisions`).
pub fn compile_handoff_brief(
    req: &HandoffRequest,
    anchored_state_id: &str,
    verified_progress: Vec<String>,
    pinned_decisions: Vec<String>,
) -> Result<HandoffBrief> {
    let agent_id = req.agent_id.trim();
    if agent_id.is_empty() {
        return Err(RlyError::Handoff(
            "cannot compile HandoffBrief: agent_id is empty".to_string(),
        ));
    }

    let anchored = anchored_state_id.trim();
    if anchored.is_empty() {
        return Err(RlyError::Handoff(
            "cannot compile HandoffBrief: anchored_state_id is empty".to_string(),
        ));
    }

    let pinned_objective = {
        let primary = req.pinned_objective.trim();
        if !primary.is_empty() {
            primary.to_string()
        } else if let Some(summary) = req.summary.as_deref().map(str::trim) {
            if !summary.is_empty() {
                summary.to_string()
            } else {
                return Err(RlyError::Handoff(
                    "cannot compile HandoffBrief: pinned_objective is empty".to_string(),
                ));
            }
        } else {
            return Err(RlyError::Handoff(
                "cannot compile HandoffBrief: pinned_objective is empty".to_string(),
            ));
        }
    };

    let mut progress_items = verified_progress;
    if let Some(summary) = req.summary.as_deref().map(str::trim) {
        if !summary.is_empty() && !progress_items.iter().any(|p| p.contains(summary)) {
            progress_items.push(format!("Summary: {summary}"));
        }
    }

    let mut brief = HandoffBrief {
        id: format!("hf_{}", new_ulid()),
        agent_id: agent_id.to_string(),
        anchored_state_id: anchored.to_string(),
        pinned_objective,
        verified_progress: clean_dedup(progress_items),
        pinned_decisions: clean_dedup(pinned_decisions),
        ruled_out_paths: clean_dedup(req.ruled_out_paths.clone()),
        next_actions: clean_dedup(req.next_actions.clone()),
        token_count: 0,
    };

    // Deterministic truncation preserving `pinned_objective` and `pinned_decisions`:
    // 1. Shed oldest `verified_progress`
    shrink_list_to_budget(&mut brief, |b| &mut b.verified_progress, true);
    // 2. Shed lowest-priority `ruled_out_paths`
    shrink_list_to_budget(&mut brief, |b| &mut b.ruled_out_paths, false);
    // 3. Shed trailing `next_actions`
    shrink_list_to_budget(&mut brief, |b| &mut b.next_actions, false);

    // 4. Extreme fallback: if `pinned_objective` + `pinned_decisions` alone exceed budget,
    //    trim individual overly long decisions proportionally first so every decision stays represented.
    if estimate_handoff_brief_tokens(&brief) > MAX_HANDOFF_BRIEF_TOKENS
        && !brief.pinned_decisions.is_empty()
    {
        let fixed_tokens = estimate_tokens(&brief.id)
            + estimate_tokens(&brief.agent_id)
            + estimate_tokens(&brief.anchored_state_id)
            + estimate_tokens(&brief.pinned_objective);
        let available_for_decisions = MAX_HANDOFF_BRIEF_TOKENS.saturating_sub(fixed_tokens);
        let count = brief.pinned_decisions.len();
        let per_decision_budget =
            available_for_decisions.saturating_sub(count.saturating_mul(2)) / count.max(1);

        if per_decision_budget >= 4 {
            for dec in &mut brief.pinned_decisions {
                *dec = truncate_to_tokens(dec, per_decision_budget);
            }
        }
        // If still over budget (e.g., thousands of decisions), shed trailing decisions.
        shrink_list_to_budget(&mut brief, |b| &mut b.pinned_decisions, false);
    }

    // 5. Absolute last resort: truncate `pinned_objective` if IDs + objective alone exceed budget.
    if estimate_handoff_brief_tokens(&brief) > MAX_HANDOFF_BRIEF_TOKENS {
        let overhead = estimate_tokens(&brief.id)
            + estimate_tokens(&brief.agent_id)
            + estimate_tokens(&brief.anchored_state_id);
        let max_obj = MAX_HANDOFF_BRIEF_TOKENS.saturating_sub(overhead).max(1);
        brief.pinned_objective = truncate_to_tokens(&brief.pinned_objective, max_obj);
    }

    brief.token_count = estimate_handoff_brief_tokens(&brief);
    validate_handoff_brief(&brief)?;
    Ok(brief)
}

/// Validate `HandoffBrief` against Relay's schema invariants and `MAX_HANDOFF_BRIEF_TOKENS` (4,000).
pub fn validate_handoff_brief(brief: &HandoffBrief) -> Result<()> {
    if brief.id.trim().is_empty() {
        return Err(RlyError::Handoff(
            "invalid HandoffBrief: `id` must not be empty".to_string(),
        ));
    }
    if brief.agent_id.trim().is_empty() {
        return Err(RlyError::Handoff(
            "invalid HandoffBrief: `agent_id` must not be empty".to_string(),
        ));
    }
    if brief.anchored_state_id.trim().is_empty() {
        return Err(RlyError::Handoff(
            "invalid HandoffBrief: `anchored_state_id` must not be empty".to_string(),
        ));
    }
    if brief.pinned_objective.trim().is_empty() {
        return Err(RlyError::Handoff(
            "invalid HandoffBrief: `pinned_objective` must not be empty".to_string(),
        ));
    }
    if brief.token_count > MAX_HANDOFF_BRIEF_TOKENS {
        return Err(RlyError::Handoff(format!(
            "invalid HandoffBrief `{}`: token_count {} exceeds MAX_HANDOFF_BRIEF_TOKENS ({})",
            brief.id, brief.token_count, MAX_HANDOFF_BRIEF_TOKENS
        )));
    }
    let estimated = estimate_handoff_brief_tokens(brief);
    if estimated > MAX_HANDOFF_BRIEF_TOKENS {
        return Err(RlyError::Handoff(format!(
            "invalid HandoffBrief `{}`: estimated token footprint {} exceeds MAX_HANDOFF_BRIEF_TOKENS ({})",
            brief.id, estimated, MAX_HANDOFF_BRIEF_TOKENS
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rly_core::HandoffTrigger;

    fn sample_request() -> HandoffRequest {
        HandoffRequest {
            agent_id: "worker-auth".to_string(),
            workspace_id: "ws_auth".to_string(),
            trigger: HandoffTrigger::ContextThreshold,
            pinned_objective: "Implement OAuth2 + PKCE login cleanly".to_string(),
            summary: Some("PKCE verifier passing unit tests".to_string()),
            ruled_out_paths: vec![
                "Fork S3a: Redis store rejected due to stateless edge runtime".to_string(),
            ],
            next_actions: vec!["Fix CheckoutHeader type mismatch and checkpoint".to_string()],
            target_compute: None,
        }
    }

    #[test]
    fn compile_and_validate_normal_handoff_brief() {
        let req = sample_request();
        let brief = compile_handoff_brief(
            &req,
            "S_01TEST",
            vec!["S1: AuthSession integrated".to_string()],
            vec!["[lead] Use Zod schemas at all API boundaries".to_string()],
        )
        .expect("compile brief");

        assert!(brief.id.starts_with("hf_"));
        assert_eq!(brief.anchored_state_id, "S_01TEST");
        assert_eq!(brief.pinned_objective, req.pinned_objective);
        assert_eq!(brief.pinned_decisions.len(), 1);
        assert!(brief
            .verified_progress
            .iter()
            .any(|p| p.contains("PKCE verifier")));
        assert_eq!(brief.token_count, estimate_handoff_brief_tokens(&brief));
        assert!(brief.token_count <= MAX_HANDOFF_BRIEF_TOKENS);
        validate_handoff_brief(&brief).expect("brief must validate");
    }

    #[test]
    fn compile_enforces_4000_token_budget_while_preserving_objective_and_decisions() {
        let mut req = sample_request();
        req.ruled_out_paths = (0..40)
            .map(|i| format!("Dead-end #{i}: {}", "x".repeat(300)))
            .collect();

        let huge_progress: Vec<String> = (0..120)
            .map(|i| format!("Progress node {i}: {}", "p".repeat(320)))
            .collect();
        let decisions = vec![
            "[lead] #dec-01: Never mutate global user CLI configs".to_string(),
            "[lead] #dec-02: Always reap Windows Job Objects on shutdown".to_string(),
        ];

        let brief1 =
            compile_handoff_brief(&req, "S_02BUDGET", huge_progress.clone(), decisions.clone())
                .expect("compile bounded brief");
        let brief2 = compile_handoff_brief(&req, "S_02BUDGET", huge_progress, decisions.clone())
            .expect("compile deterministic brief");

        assert!(brief1.token_count <= MAX_HANDOFF_BRIEF_TOKENS);
        assert_eq!(brief1.token_count, estimate_handoff_brief_tokens(&brief1));
        assert_eq!(brief1.pinned_objective, req.pinned_objective);
        assert_eq!(brief1.pinned_decisions, decisions);
        validate_handoff_brief(&brief1).expect("bounded brief must pass validation");

        // Truncation must be completely deterministic across invocations.
        assert_eq!(brief1.verified_progress, brief2.verified_progress);
        assert_eq!(brief1.ruled_out_paths, brief2.ruled_out_paths);
        assert_eq!(brief1.next_actions, brief2.next_actions);
        assert_eq!(brief1.token_count, brief2.token_count);
    }

    #[test]
    fn validate_rejects_schema_violations_and_oversized_briefs() {
        let valid = compile_handoff_brief(
            &sample_request(),
            "S_03VAL",
            vec!["done".to_string()],
            vec!["dec-1".to_string()],
        )
        .expect("valid brief");

        let mut bad_id = valid.clone();
        bad_id.id = "   ".to_string();
        assert!(validate_handoff_brief(&bad_id).is_err());

        let mut bad_obj = valid.clone();
        bad_obj.pinned_objective = String::new();
        assert!(validate_handoff_brief(&bad_obj).is_err());

        let mut bad_count = valid.clone();
        bad_count.token_count = MAX_HANDOFF_BRIEF_TOKENS + 1;
        assert!(validate_handoff_brief(&bad_count).is_err());

        // Even if token_count claims 10, oversized payload must be rejected.
        let mut forged = valid.clone();
        forged.token_count = 10;
        forged.verified_progress = vec!["z".repeat(MAX_HANDOFF_BRIEF_TOKENS * 5)];
        assert!(validate_handoff_brief(&forged).is_err());
    }
}
