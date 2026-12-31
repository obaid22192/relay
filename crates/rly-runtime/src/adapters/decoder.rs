//! Per-process stream decoding: turns vendor lines into [`StreamEvent`]s whose usage follows the
//! `TokenUsage` contract (billing counters are deltas, `context_used` is the latest call's gauge).
//!
//! `AgentAdapter::parse_stream_line` sees one line at a time and yields at most one event, but
//! usage needs memory of the session and may share a line with text. What the CLIs report
//! (captured from Claude Code 2.1.357 and `agy` 1.6.3):
//!
//! | | per model call | closing `result` |
//! | :-- | :-- | :-- |
//! | Claude Code | `assistant.message.usage`, repeated for every content block, `output_tokens` still partial | `usage` = this turn without subagents, `usage.iterations` = its last call, `total_cost_usd` and `modelUsage` = **whole session** |
//! | `agy` | `step_update.usage` on each finished `agent_response`, exact | `usage` = **whole conversation**, including turns before a `--resume` |
//!
//! Per-call usage is therefore forwarded as gauge-only `Usage` events, and each turn is billed
//! once, by its `TurnComplete`.

use rly_core::{AgentAdapter, StreamEvent, TokenUsage};
use serde_json::Value;

use super::parse::{first_f64, first_str, first_u64, parse_token_usage};

pub(crate) struct StreamDecoder {
    adapter: Box<dyn AgentAdapter>,
    session_id: Option<String>,
    /// Model of the latest main-loop call (Claude Code).
    model: Option<String>,
    /// Latest gauge value, `0` until a call reported one.
    context_used: u64,
    /// Billing of the current turn's finished calls (`agy`).
    turn: TokenUsage,
    /// Highest session-wide counters reported so far.
    session: TokenUsage,
}

impl StreamDecoder {
    pub(crate) fn new(adapter: Box<dyn AgentAdapter>) -> Self {
        Self {
            adapter,
            session_id: None,
            model: None,
            context_used: 0,
            turn: TokenUsage::default(),
            session: TokenUsage::default(),
        }
    }

    pub(crate) fn decode(&mut self, line: &str) -> Vec<StreamEvent> {
        let mut events: Vec<StreamEvent> =
            self.adapter.parse_stream_line(line).into_iter().collect();
        if let Some(StreamEvent::SessionInit { session_id, .. }) = events.first() {
            self.session_id = Some(session_id.clone());
        }
        let closes_turn = matches!(events.first(), Some(StreamEvent::TurnComplete { .. }));
        if closes_turn || line.contains("\"usage\"") {
            if let Ok(val) = serde_json::from_str::<Value>(line.trim()) {
                match self.adapter.cli_name() {
                    "claude" => self.track_claude(&val, &mut events),
                    "agy" => self.track_agy(&val, &mut events),
                    _ => {}
                }
            }
        }
        events
    }

    fn track_claude(&mut self, val: &Value, events: &mut Vec<StreamEvent>) {
        match first_str(val, &["type"]) {
            // Subagents have a context window of their own.
            Some("assistant") if first_str(val, &["parent_tool_use_id"]).is_none() => {
                let Some(message) = val.get("message") else {
                    return;
                };
                if let Some(usage) = parse_token_usage(message.get("usage"), val) {
                    if self.observe_call(&usage, events) {
                        self.model = first_str(message, &["model"]).map(ToString::to_string);
                    }
                }
            }
            Some("result") => {
                let Some(StreamEvent::TurnComplete {
                    usage: Some(usage), ..
                }) = events.first_mut()
                else {
                    return;
                };
                let session_cost = self.session.cost_usd.max(usage.cost_usd);
                usage.cost_usd =
                    cost_since_last_result(val).unwrap_or(session_cost - self.session.cost_usd);
                self.session.cost_usd = session_cost;
                if let Some(window) = model_context_window(val, self.model.as_deref()) {
                    usage.context_window = window;
                }
                self.settle_gauge(usage);
            }
            _ => {}
        }
    }

    fn track_agy(&mut self, val: &Value, events: &mut Vec<StreamEvent>) {
        match first_str(val, &["event"]) {
            Some("step_update") => {
                let step = &val["step_update"];
                let conversation = first_str(step, &["conversation_id"]);
                if conversation.is_some()
                    && self.session_id.is_some()
                    && conversation != self.session_id.as_deref()
                {
                    return;
                }
                if let Some(usage) = step
                    .get("usage")
                    .and_then(|usage| parse_token_usage(Some(usage), step))
                {
                    self.turn.accumulate(&usage);
                    self.observe_call(&usage, events);
                }
            }
            Some("result") => {
                let Some(StreamEvent::TurnComplete { usage, .. }) = events.first_mut() else {
                    return;
                };
                let turn = std::mem::take(&mut self.turn);
                if let Some(total) = usage.as_mut() {
                    self.take_session_delta(total);
                }
                if turn.billed_tokens() > 0 {
                    // Exact even when the conversation total includes turns before a resume.
                    *usage = Some(TokenUsage {
                        context_window: usage.as_ref().map_or(0, |u| u.context_window),
                        ..turn
                    });
                }
                if let Some(usage) = usage {
                    self.settle_gauge(usage);
                }
            }
            _ => {}
        }
    }

    /// Record one main-loop model call, reporting its gauge when it moved.
    fn observe_call(&mut self, call: &TokenUsage, events: &mut Vec<StreamEvent>) -> bool {
        let context_used = TokenUsage::single_call_context(
            call.input_tokens,
            call.cache_read_tokens,
            call.cache_write_tokens,
            call.output_tokens,
        );
        // Zero usage marks a synthetic message (an API error shown as text), not a call.
        if context_used == 0 {
            return false;
        }
        if context_used != self.context_used {
            self.context_used = context_used;
            events.push(StreamEvent::Usage {
                usage: TokenUsage {
                    context_used,
                    context_window: 0,
                    ..TokenUsage::default()
                },
            });
        }
        true
    }

    /// Make a closing usage carry the gauge, keeping the value it reports itself.
    fn settle_gauge(&mut self, usage: &mut TokenUsage) {
        if usage.context_used > 0 {
            self.context_used = usage.context_used;
        } else {
            usage.context_used = self.context_used;
        }
    }

    /// Rewrite session-wide counters to what was added since the last report. The highest total
    /// is kept, so a failed turn reporting zeros does not reset the baseline.
    fn take_session_delta(&mut self, usage: &mut TokenUsage) {
        let session = &mut self.session;
        for (value, total) in [
            (&mut usage.input_tokens, &mut session.input_tokens),
            (&mut usage.output_tokens, &mut session.output_tokens),
            (&mut usage.cache_read_tokens, &mut session.cache_read_tokens),
            (
                &mut usage.cache_write_tokens,
                &mut session.cache_write_tokens,
            ),
        ] {
            let previous = *total;
            *total = previous.max(*value);
            *value = value.saturating_sub(previous);
        }
    }
}

/// Cost of one Claude turn. Unlike the difference between two `total_cost_usd` values, it does not
/// charge the first turn after a `--resume` for the whole history.
fn cost_since_last_result(result: &Value) -> Option<f64> {
    let models = result.get("model_usage_since_last_result")?.as_object()?;
    Some(
        models
            .values()
            .filter_map(|entry| first_f64(entry, &["costUSD"]))
            .sum(),
    )
}

/// Window of the main-loop `model` in a Claude `result`. `modelUsage` also lists the models of
/// subagents and helper calls, whose windows may differ.
fn model_context_window(result: &Value, model: Option<&str>) -> Option<u64> {
    let models = result.get("modelUsage")?.as_object()?;
    let is_main = |(key, entry): &(&String, &Value)| {
        // Keys may carry a variant suffix such as `[1m]`.
        let name = key.split('[').next().unwrap_or(key);
        model.is_some_and(|m| m == name || first_str(entry, &["canonicalModel"]) == Some(m))
    };
    let busiest = || {
        models.iter().max_by_key(|(_, entry)| {
            first_u64(entry, &["inputTokens"]).unwrap_or(0)
                + first_u64(entry, &["cacheReadInputTokens"]).unwrap_or(0)
        })
    };
    let (_, entry) = models.iter().find(is_main).or_else(busiest)?;
    first_u64(entry, &["contextWindow"])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::{AntigravityAdapter, ClaudeAdapter};

    fn usages(events: &[StreamEvent]) -> Vec<TokenUsage> {
        events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::Usage { usage } => Some(usage.clone()),
                StreamEvent::TurnComplete { usage, .. } => usage.clone(),
                _ => None,
            })
            .collect()
    }

    fn decode_all(decoder: &mut StreamDecoder, lines: &[&str]) -> Vec<StreamEvent> {
        lines.iter().flat_map(|line| decoder.decode(line)).collect()
    }

    fn total(events: &[StreamEvent]) -> TokenUsage {
        let mut total = TokenUsage {
            context_window: 0,
            ..TokenUsage::default()
        };
        for usage in usages(events) {
            total.accumulate(&usage);
        }
        total
    }

    fn close_to(actual: f64, expected: f64) {
        assert!((actual - expected).abs() < 1e-9, "{actual} != {expected}");
    }

    // Captured from one `claude` 2.1.357 process running three turns on Haiku, the second with a
    // foreground subagent (ids, texts and unused fields shortened).
    const CLAUDE_TURN_1: &[&str] = &[
        r#"{"type":"system","subtype":"init","session_id":"s1","model":"claude-haiku-5-5"}"#,
        r#"{"type":"assistant","message":{"model":"claude-haiku-5-5","id":"msg_1","content":[{"type":"tool_use","id":"t1","name":"Read","input":{}}],"usage":{"input_tokens":2,"cache_creation_input_tokens":13273,"cache_read_input_tokens":20699,"output_tokens":16}},"parent_tool_use_id":null,"session_id":"s1"}"#,
        r#"{"type":"assistant","message":{"model":"claude-haiku-5-5","id":"msg_2","content":[{"type":"text","text":"alpha"}],"usage":{"input_tokens":2,"cache_creation_input_tokens":130,"cache_read_input_tokens":33972,"output_tokens":5}},"parent_tool_use_id":null,"session_id":"s1"}"#,
        r#"{"type":"result","subtype":"success","is_error":false,"result":"alpha","session_id":"s1","total_cost_usd":0.00327671,"usage":{"input_tokens":4,"cache_creation_input_tokens":13403,"cache_read_input_tokens":54671,"output_tokens":98,"iterations":[{"input_tokens":2,"output_tokens":5,"cache_read_input_tokens":33972,"cache_creation_input_tokens":130,"type":"message"}]},"modelUsage":{"claude-haiku-5-5":{"inputTokens":4,"outputTokens":98,"cacheReadInputTokens":54671,"cacheCreationInputTokens":13403,"costUSD":0.00327671,"contextWindow":1000000,"canonicalModel":"claude-haiku-5-5"}}}"#,
    ];
    const CLAUDE_TURN_2: &[&str] = &[
        r#"{"type":"assistant","message":{"model":"claude-haiku-5-5","id":"msg_3","content":[{"type":"tool_use","id":"t2","name":"Agent","input":{}}],"usage":{"input_tokens":2,"cache_creation_input_tokens":97,"cache_read_input_tokens":34102,"output_tokens":16}},"parent_tool_use_id":null,"session_id":"s1"}"#,
        r#"{"type":"assistant","message":{"model":"claude-haiku-5-5","id":"msg_4","content":[{"type":"tool_use","id":"t3","name":"Read","input":{}}],"usage":{"input_tokens":2,"cache_creation_input_tokens":1771,"cache_read_input_tokens":27517,"output_tokens":17}},"parent_tool_use_id":"t2","session_id":"s1"}"#,
        r#"{"type":"assistant","message":{"model":"claude-haiku-5-5","id":"msg_5","content":[{"type":"text","text":"beta gamma"}],"usage":{"input_tokens":2,"cache_creation_input_tokens":589,"cache_read_input_tokens":34199,"output_tokens":8}},"parent_tool_use_id":null,"session_id":"s1"}"#,
        r#"{"type":"result","subtype":"success","is_error":false,"result":"beta gamma","session_id":"s1","total_cost_usd":0.00860422,"usage":{"input_tokens":4,"cache_creation_input_tokens":686,"cache_read_input_tokens":68301,"output_tokens":318,"iterations":[{"input_tokens":2,"output_tokens":8,"cache_read_input_tokens":34199,"cache_creation_input_tokens":589,"type":"message"}]},"modelUsage":{"claude-haiku-5-5":{"inputTokens":14,"outputTokens":620,"cacheReadInputTokens":179777,"cacheCreationInputTokens":43507,"costUSD":0.00860422,"contextWindow":1000000,"canonicalModel":"claude-haiku-5-5"}}}"#,
    ];

    #[test]
    fn claude_gauge_follows_the_main_loop_and_turns_are_billed_once() {
        let mut decoder = StreamDecoder::new(Box::new(ClaudeAdapter));
        let first = decode_all(&mut decoder, CLAUDE_TURN_1);
        let gauges: Vec<u64> = usages(&first).iter().map(|u| u.context_used).collect();
        assert_eq!(gauges, [33_990, 34_109, 34_109]);
        // The content that shares a line with the usage is still forwarded, and first.
        assert!(matches!(first[1], StreamEvent::ToolUse { .. }));
        assert!(matches!(first[3], StreamEvent::AssistantText { .. }));

        let turn = total(&first);
        assert_eq!(
            (
                turn.input_tokens,
                turn.output_tokens,
                turn.cache_read_tokens,
                turn.cache_write_tokens
            ),
            (4, 98, 54_671, 13_403)
        );
        assert_eq!(turn.context_window, 1_000_000);

        let second = decode_all(&mut decoder, CLAUDE_TURN_2);
        let gauges: Vec<u64> = usages(&second).iter().map(|u| u.context_used).collect();
        assert_eq!(
            gauges,
            [34_217, 34_798, 34_798],
            "the subagent call is not counted"
        );

        let session = total(&[first, second].concat());
        assert_eq!(session.input_tokens, 8);
        assert_eq!(session.cache_read_tokens, 122_972);
        assert_eq!(session.reported_context_tokens(), 34_798);
        close_to(session.cost_usd, 0.008_604_22);
    }

    #[test]
    fn claude_blocks_of_one_message_report_the_gauge_once() {
        // Captured: a thinking block and a tool call of the same message, one line each.
        let mut decoder = StreamDecoder::new(Box::new(ClaudeAdapter));
        let events = decode_all(
            &mut decoder,
            &[
                r#"{"type":"assistant","message":{"model":"claude-haiku-5-5","id":"msg_1","content":[{"type":"thinking","thinking":"","signature":"x"}],"usage":{"input_tokens":2,"cache_creation_input_tokens":224,"cache_read_input_tokens":34050,"output_tokens":2}},"parent_tool_use_id":null}"#,
                r#"{"type":"assistant","message":{"model":"claude-haiku-5-5","id":"msg_1","content":[{"type":"tool_use","id":"t1","name":"Read","input":{}}],"usage":{"input_tokens":2,"cache_creation_input_tokens":224,"cache_read_input_tokens":34050,"output_tokens":2}},"parent_tool_use_id":null}"#,
            ],
        );
        assert_eq!(events.len(), 2, "{events:?}");
        let usage = total(&events);
        assert_eq!((usage.context_used, usage.billed_tokens()), (34_278, 0));
    }

    #[test]
    fn claude_failed_turn_keeps_gauge_and_cost_baseline() {
        let mut decoder = StreamDecoder::new(Box::new(ClaudeAdapter));
        let first = decode_all(&mut decoder, CLAUDE_TURN_1);
        let failed = decode_all(
            &mut decoder,
            &[
                r#"{"type":"assistant","message":{"model":"<synthetic>","id":"m","content":[{"type":"text","text":"API Error"}],"usage":{"input_tokens":0,"output_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}},"parent_tool_use_id":null}"#,
                r#"{"type":"result","subtype":"success","is_error":true,"result":"API Error","total_cost_usd":0,"usage":{"input_tokens":0,"output_tokens":0,"iterations":[]},"modelUsage":{}}"#,
            ],
        );
        let second = decode_all(&mut decoder, CLAUDE_TURN_2);
        assert_eq!(
            total(&[first.clone(), failed.clone()].concat()).context_used,
            34_109
        );
        close_to(
            total(&[first, failed, second].concat()).cost_usd,
            0.008_604_22,
        );
    }

    #[test]
    fn claude_resumed_session_bills_only_its_own_turns() {
        // Captured after `--resume`: `total_cost_usd` still includes the earlier process.
        let mut decoder = StreamDecoder::new(Box::new(ClaudeAdapter));
        let events = decoder.decode(
            r#"{"type":"result","subtype":"success","is_error":false,"result":"delta","total_cost_usd":0.00975772,"usage":{"input_tokens":2,"cache_creation_input_tokens":102,"cache_read_input_tokens":34966,"output_tokens":4},"model_usage_since_last_result":{"claude-haiku-5-5":{"costUSD":0.00037226}}}"#,
        );
        close_to(total(&events).cost_usd, 0.000_372_26);
    }

    #[test]
    fn claude_window_is_the_main_models() {
        let result = serde_json::json!({"modelUsage": {
            "claude-haiku-5-5": {"inputTokens": 900_000, "contextWindow": 200_000},
            "claude-opus-5-6[1m]": {"inputTokens": 10, "contextWindow": 1_000_000},
        }});
        assert_eq!(
            model_context_window(&result, Some("claude-opus-5-6")),
            Some(1_000_000)
        );
        assert_eq!(model_context_window(&result, None), Some(200_000));
        assert_eq!(model_context_window(&serde_json::json!({}), None), None);
    }

    // Captured from one `agy` 1.6.3 process running two turns (ids, texts and paths shortened).
    const AGY_TURN_1: &[&str] = &[
        r#"{"event":"init","conversation_id":"c1","init":{"model":"gemini-4-neon-low"}}"#,
        r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":1,"state":"DONE","step_type":"agent_response","duration_seconds":4.4,"usage":{"input_tokens":14978,"output_tokens":224,"thinking_tokens":165,"cache_read_tokens":0,"total_tokens":15202}}}"#,
        r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":3,"state":"DONE","step_type":"agent_response","duration_seconds":3.2,"usage":{"input_tokens":2473,"output_tokens":66,"thinking_tokens":7,"cache_read_tokens":12760,"total_tokens":2539}}}"#,
        r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":5,"state":"DONE","step_type":"agent_response","text_delta":"\n","duration_seconds":5.2,"usage":{"input_tokens":2146,"output_tokens":155,"thinking_tokens":44,"cache_read_tokens":13184,"total_tokens":2301}}}"#,
        r#"{"event":"result","result":{"conversation_id":"c1","status":"SUCCESS","response":"alpha beta\n","num_turns":1,"usage":{"input_tokens":19597,"output_tokens":445,"thinking_tokens":216,"cache_read_tokens":25944,"total_tokens":20042}}}"#,
    ];
    const AGY_TURN_2: &[&str] = &[
        r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":7,"state":"DONE","step_type":"agent_response","duration_seconds":3.3,"usage":{"input_tokens":2285,"output_tokens":68,"thinking_tokens":9,"cache_read_tokens":13281,"total_tokens":2353}}}"#,
        r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":9,"state":"DONE","step_type":"agent_response","text_delta":"\n","duration_seconds":3.2,"usage":{"input_tokens":2148,"output_tokens":71,"thinking_tokens":15,"cache_read_tokens":13517,"total_tokens":2219}}}"#,
        r#"{"event":"result","result":{"conversation_id":"c1","status":"SUCCESS","response":"gamma\n","num_turns":2,"usage":{"input_tokens":24030,"output_tokens":584,"thinking_tokens":240,"cache_read_tokens":52742,"total_tokens":24614}}}"#,
    ];

    #[test]
    fn agy_gauge_is_the_latest_call_and_turns_are_billed_once() {
        let mut decoder = StreamDecoder::new(Box::new(AntigravityAdapter));
        let first = decode_all(&mut decoder, AGY_TURN_1);
        let gauges: Vec<u64> = usages(&first).iter().map(|u| u.context_used).collect();
        assert_eq!(gauges, [15_202, 15_299, 15_485, 15_485]);
        let turn = total(&first);
        assert_eq!(
            (
                turn.input_tokens,
                turn.output_tokens,
                turn.cache_read_tokens
            ),
            (19_597, 445, 25_944)
        );
        assert_eq!(turn.context_window, 0, "agy reports no window");

        let second = decode_all(&mut decoder, AGY_TURN_2);
        let session = total(&[first, second].concat());
        assert_eq!(
            (
                session.input_tokens,
                session.output_tokens,
                session.cache_read_tokens
            ),
            (24_030, 584, 52_742)
        );
        assert_eq!(session.context_used, 15_736);
    }

    #[test]
    fn agy_resumed_conversation_bills_only_its_own_turns() {
        // Captured after `--resume`: the result still counts the two turns above.
        let mut decoder = StreamDecoder::new(Box::new(AntigravityAdapter));
        let events = decode_all(
            &mut decoder,
            &[
                AGY_TURN_1[0],
                r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":12,"state":"DONE","step_type":"agent_response","text_delta":"\n","usage":{"input_tokens":15945,"output_tokens":14,"thinking_tokens":12,"cache_read_tokens":0,"total_tokens":15959}}}"#,
                r#"{"event":"result","result":{"conversation_id":"c1","status":"SUCCESS","response":"delta\n","num_turns":3,"usage":{"input_tokens":39975,"output_tokens":598,"thinking_tokens":252,"cache_read_tokens":52742,"total_tokens":40573}}}"#,
            ],
        );
        let usage = total(&events);
        assert_eq!(
            (usage.billed_tokens(), usage.context_used),
            (15_959, 15_959)
        );
    }

    #[test]
    fn agy_turns_without_step_usage_fall_back_to_the_session_delta() {
        let mut decoder = StreamDecoder::new(Box::new(AntigravityAdapter));
        let mut turn = |input: u64| {
            let line = format!(
                r#"{{"event":"result","result":{{"status":"SUCCESS","usage":{{"input_tokens":{input}}}}}}}"#
            );
            usages(&decoder.decode(&line))[0].clone()
        };
        assert_eq!(turn(100).input_tokens, 100);
        assert_eq!(turn(0).input_tokens, 0);
        let last = turn(250);
        assert_eq!((last.input_tokens, last.context_used), (150, 0));
    }

    #[test]
    fn agy_failed_turn_still_bills_its_finished_calls() {
        let mut decoder = StreamDecoder::new(Box::new(AntigravityAdapter));
        let mut lines = AGY_TURN_1[..3].to_vec();
        lines.push(r#"{"event":"result","result":{"conversation_id":"c1","status":"ERROR","error":"quota exceeded"}}"#);
        // Another conversation's step does not move this agent's gauge.
        lines.insert(2, r#"{"event":"step_update","step_update":{"conversation_id":"other","step_type":"agent_response","state":"DONE","usage":{"input_tokens":900000,"output_tokens":1}}}"#);
        let events = decode_all(&mut decoder, &lines);
        assert!(matches!(
            events.last(),
            Some(StreamEvent::TurnComplete { is_error: true, .. })
        ));
        let usage = total(&events);
        assert_eq!((usage.input_tokens, usage.context_used), (17_451, 15_299));
    }
}
