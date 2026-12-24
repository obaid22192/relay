//! Key handling: changes the model and says what the app has to do. No terminal, no network.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use rly_core::{ComputeProfile, RuntimeAgentInfo};

use super::model::{
    Action, AgentRow, ComputeForm, Message, Modal, Model, Panel, Selected, EFFORTS,
};

const PAGE: isize = 10;

/// Enter must be let go for this long before it confirms anything.
const ENTER_QUIET_MS: u64 = 300;
/// The same for a confirmation that Enter itself opened. Terminals usually do not mark repeated
/// keys, and the first repeat of a held key comes after 250 to 700 ms.
const ENTER_QUIET_AFTER_ENTER_MS: u64 = 800;

/// So many different characters at once are pasted, not typed.
const PASTE_KEYS: usize = 4;
/// The rest of a paste follows within this time.
const PASTE_GAP_MS: u64 = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    Key(KeyEvent),
    Paste(String),
}

/// Finds pasted text among key presses, for Windows, where a paste arrives as keys.
#[derive(Debug, Default)]
pub struct PasteDetector {
    pasted_at_ms: u64,
}

impl PasteDetector {
    /// `keys` are all that were waiting at `now_ms`.
    pub fn sort(&mut self, keys: Vec<KeyEvent>, now_ms: u64) -> Vec<Input> {
        let text: String = keys.iter().filter_map(typed_char).collect();
        // A held key that piled up is not a paste.
        let varied = text.chars().any(|c| !text.starts_with(c));
        let is_burst = varied && text.chars().count() >= PASTE_KEYS;
        let is_rest = !text.is_empty() && now_ms.abs_diff(self.pasted_at_ms) < PASTE_GAP_MS;
        if !is_burst && !is_rest {
            return keys.into_iter().map(Input::Key).collect();
        }
        self.pasted_at_ms = now_ms;
        vec![Input::Paste(text)]
    }
}

fn typed_char(key: &KeyEvent) -> Option<char> {
    // Ctrl+Alt is AltGr, which types characters.
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    if key.kind == KeyEventKind::Release || ctrl != key.modifiers.contains(KeyModifiers::ALT) {
        return None;
    }
    match key.code {
        KeyCode::Char(c) => Some(c),
        KeyCode::Enter => Some('\n'),
        KeyCode::Tab => Some('\t'),
        _ => None,
    }
}

/// Pasted text goes into the text fields of the compute form and nowhere else.
pub fn on_paste(model: &mut Model, text: &str) {
    if let Some(Modal::Compute(form)) = &mut model.modal {
        if let Some(field) = text_field(form) {
            field.extend(text.chars().filter(|c| !c.is_control()));
        }
    }
}

/// What the app does after a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    Quit,
    Refetch,
    /// Fetch this state with its full report.
    FetchState(String),
    /// Confirmed by the operator: send it.
    Run(Action),
    Attach(String),
}

pub fn on_key(model: &mut Model, key: KeyEvent) -> Option<Effect> {
    let confirming = |model: &Model| matches!(model.modal, Some(Modal::Confirm(_)));
    let is_enter = key.code == KeyCode::Enter;
    let was_confirming = confirming(model);
    if was_confirming && is_enter && key.kind != KeyEventKind::Release {
        let (since, quiet_ms) = model.enter_guard;
        if key.kind == KeyEventKind::Repeat || model.now_ms.abs_diff(since) < quiet_ms {
            // Still held, or held again: the wait starts over.
            model.enter_guard = (model.now_ms, ENTER_QUIET_MS);
            return None;
        }
    }
    let effect = handle_key(model, key);
    if !was_confirming && confirming(model) {
        let quiet_ms = if is_enter {
            ENTER_QUIET_AFTER_ENTER_MS
        } else {
            ENTER_QUIET_MS
        };
        model.enter_guard = (model.now_ms, quiet_ms);
    }
    effect
}

fn handle_key(model: &mut Model, key: KeyEvent) -> Option<Effect> {
    if key.kind == KeyEventKind::Release {
        return None;
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    if ctrl && matches!(key.code, KeyCode::Char('c' | 'C')) {
        return Some(Effect::Quit);
    }
    if ctrl || key.modifiers.contains(KeyModifiers::ALT) {
        // AltGr arrives as Ctrl+Alt and types characters such as `@` in the form.
        let typing = matches!(model.modal, Some(Modal::Compute(_)));
        if !(typing && ctrl && key.modifiers.contains(KeyModifiers::ALT)) {
            return None;
        }
    }
    match model.modal.take() {
        Some(modal) => on_modal_key(model, modal, key.code),
        None => on_panel_key(model, key.code),
    }
}

fn on_panel_key(model: &mut Model, code: KeyCode) -> Option<Effect> {
    match code {
        KeyCode::Char('q') => return Some(Effect::Quit),
        KeyCode::Char('?') => model.modal = Some(Modal::Help),
        KeyCode::Char('r') => return Some(Effect::Refetch),
        KeyCode::Esc => model.message = None,
        KeyCode::Tab => model.focus = model.focus.next(),
        KeyCode::BackTab => model.focus = model.focus.previous(),
        KeyCode::Up | KeyCode::Char('k') => model.move_selection(-1),
        KeyCode::Down | KeyCode::Char('j') => model.move_selection(1),
        KeyCode::PageUp => model.move_selection(-PAGE),
        KeyCode::PageDown => model.move_selection(PAGE),
        KeyCode::Enter => {
            model.modal = Some(Modal::Detail { scroll: 0 });
            if let Selected::State(node) = model.selected() {
                return Some(Effect::FetchState(node.id.clone()));
            }
        }
        KeyCode::Char('h') => {
            if let Some(agent) = running_agent(model) {
                let agent_id = agent.agent_id;
                model.modal = Some(Modal::Confirm(Action::Handoff { agent_id }));
            }
        }
        KeyCode::Char('e') => {
            if let Some(agent) = running_agent(model) {
                model.modal = Some(Modal::Compute(ComputeForm {
                    agent_id: agent.agent_id,
                    cli: agent.compute.cli,
                    model: agent.compute.model,
                    effort: agent.compute.effort,
                    field: 1,
                }));
            }
        }
        KeyCode::Char('a') => return running_agent(model).map(|a| Effect::Attach(a.agent_id)),
        KeyCode::Char('g') => model.modal = Some(Modal::Confirm(Action::GateRun)),
        KeyCode::Char('p') => {
            let target_branch = model.snapshot.promote_target_branch.clone();
            if target_branch == "HEAD" {
                // Sent as a name, it would become a branch called HEAD.
                complain(
                    model,
                    "No branch is checked out; use `rly promote --branch <name>`.",
                );
                return None;
            }
            let workspace = match model.selected() {
                Selected::State(node) if model.focus == Panel::Dag => {
                    let name = model.workspace_name(&node.workspace_id).to_string();
                    Some((node.workspace_id.clone(), name))
                }
                _ => None,
            };
            model.modal = Some(match workspace {
                Some(workspace) => Modal::PromoteScope {
                    workspace,
                    target_branch,
                },
                None => Modal::Confirm(Action::Promote {
                    workspace: None,
                    target_branch,
                }),
            });
        }
        KeyCode::Char(answer @ ('y' | 'n')) => match model.selected_approval() {
            Some(approval) => {
                model.modal = Some(Modal::Confirm(Action::Resolve {
                    approval_id: approval.id.clone(),
                    agent_id: approval.agent_id.clone(),
                    approve: answer == 'y',
                }));
            }
            None => complain(model, "No approval is waiting."),
        },
        _ => {}
    }
    None
}

/// `modal` was taken out of the model; it is put back unless the key closes it.
fn on_modal_key(model: &mut Model, modal: Modal, code: KeyCode) -> Option<Effect> {
    if code == KeyCode::Esc {
        return None;
    }
    let keep = match modal {
        Modal::Help => match code {
            KeyCode::Char('q') => return Some(Effect::Quit),
            KeyCode::Enter | KeyCode::Char('?') => return None,
            _ => Modal::Help,
        },
        Modal::Detail { scroll } => Modal::Detail {
            scroll: match code {
                KeyCode::Char('q') => return Some(Effect::Quit),
                KeyCode::Enter => return None,
                KeyCode::Up | KeyCode::Char('k') => scroll.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => scroll.saturating_add(1),
                KeyCode::PageUp => scroll.saturating_sub(PAGE as usize),
                KeyCode::PageDown => scroll.saturating_add(PAGE as usize),
                KeyCode::Home => 0,
                KeyCode::End => usize::MAX,
                _ => scroll,
            },
        },
        Modal::Confirm(action) => match code {
            KeyCode::Enter => return start(model, action),
            KeyCode::Char('n') => return None,
            _ => Modal::Confirm(action),
        },
        Modal::PromoteScope {
            workspace,
            target_branch,
        } => {
            let workspace = match code {
                KeyCode::Char('w') => Some(workspace),
                KeyCode::Char('a') => None,
                _ => {
                    model.modal = Some(Modal::PromoteScope {
                        workspace,
                        target_branch,
                    });
                    return None;
                }
            };
            Modal::Confirm(Action::Promote {
                workspace,
                target_branch,
            })
        }
        Modal::Compute(form) => on_form_key(model, form, code),
    };
    model.modal = Some(keep);
    None
}

fn on_form_key(model: &mut Model, mut form: ComputeForm, code: KeyCode) -> Modal {
    const FIELDS: usize = 3;
    match code {
        KeyCode::Tab | KeyCode::Down => form.field = (form.field + 1) % FIELDS,
        KeyCode::BackTab | KeyCode::Up => form.field = (form.field + FIELDS - 1) % FIELDS,
        KeyCode::Left | KeyCode::Right if form.field == 2 => {
            let at = EFFORTS.iter().position(|e| *e == form.effort).unwrap_or(0);
            let to = match code {
                KeyCode::Left => at.saturating_sub(1),
                _ => (at + 1).min(EFFORTS.len() - 1),
            };
            form.effort = EFFORTS[to];
        }
        KeyCode::Backspace => {
            if let Some(text) = text_field(&mut form) {
                text.pop();
            }
        }
        KeyCode::Char(c) => {
            if let Some(text) = text_field(&mut form) {
                text.push(c);
            }
        }
        KeyCode::Enter => {
            let (cli, model_name) = (form.cli.trim(), form.model.trim());
            if cli.is_empty() || model_name.is_empty() {
                complain(model, "CLI and model must not be empty.");
            } else {
                return Modal::Confirm(Action::Compute {
                    agent_id: form.agent_id.clone(),
                    compute: ComputeProfile {
                        cli: cli.to_string(),
                        model: model_name.to_string(),
                        effort: form.effort,
                    },
                });
            }
        }
        _ => {}
    }
    Modal::Compute(form)
}

fn text_field(form: &mut ComputeForm) -> Option<&mut String> {
    match form.field {
        0 => Some(&mut form.cli),
        1 => Some(&mut form.model),
        _ => None,
    }
}

fn start(model: &mut Model, action: Action) -> Option<Effect> {
    if model.in_flight.contains(&action) {
        complain(model, "That is already running.");
        return None;
    }
    model.message = None;
    model.in_flight.push(action.clone());
    Some(Effect::Run(action))
}

/// The selected agent, if `rlyd` can act on it; says why not otherwise.
fn running_agent(model: &mut Model) -> Option<RuntimeAgentInfo> {
    let problem = match model.selected_agent() {
        Some(AgentRow::Known(agent)) => return Some(agent.clone()),
        Some(AgentRow::Restored(agent)) => format!(
            "{} is not running; start it with `rly up` or `rly run`.",
            agent.agent_id
        ),
        None => "There is no agent to act on.".to_string(),
    };
    complain(model, &problem);
    None
}

fn complain(model: &mut Model, text: &str) {
    model.message = Some(Message {
        text: text.to_string(),
        is_error: true,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::fixture::{busy_model, empty_snapshot, fetched, NOW_MS};
    use crate::tui::model::Connection;
    use rly_core::EffortLevel;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// Press the keys in order, one per second; every effect they had.
    fn press(model: &mut Model, codes: &[KeyCode]) -> Vec<Effect> {
        let mut effects = Vec::new();
        for code in codes {
            model.now_ms += 1000;
            effects.extend(on_key(model, key(*code)));
        }
        effects
    }

    /// Enter after `wait_ms`.
    fn enter_after(model: &mut Model, wait_ms: u64) -> Option<Effect> {
        model.now_ms += wait_ms;
        on_key(model, key(KeyCode::Enter))
    }

    fn promote_all() -> Action {
        Action::Promote {
            workspace: None,
            target_branch: "main".to_string(),
        }
    }

    fn chars(text: &str) -> Vec<KeyCode> {
        text.chars().map(KeyCode::Char).collect()
    }

    /// `key` must open a confirmation first; returns what Enter then sends.
    #[track_caller]
    fn confirmed(model: &mut Model, key: char) -> Action {
        assert_eq!(press(model, &[KeyCode::Char(key)]), []);
        assert!(matches!(model.modal, Some(Modal::Confirm(_))), "{key}");

        let mut cancelled = model.clone();
        for cancel in [KeyCode::Esc, KeyCode::Char('n')] {
            let mut model = model.clone();
            assert_eq!(press(&mut model, &[cancel, KeyCode::Enter]), [], "{key}");
            assert!(model.in_flight.is_empty());
        }
        // Pressing the action key again is not a confirmation.
        if key != 'n' {
            assert_eq!(press(&mut cancelled, &[KeyCode::Char(key)]), []);
        }

        let effects = press(model, &[KeyCode::Enter]);
        assert_eq!(model.modal, None);
        match effects.as_slice() {
            [Effect::Run(action)] => action.clone(),
            other => panic!("{key}: {other:?}"),
        }
    }

    #[test]
    fn every_change_needs_enter_before_it_is_sent() {
        let mut model = busy_model();
        assert_eq!(
            confirmed(&mut model, 'h'),
            Action::Handoff {
                agent_id: "worker-a".to_string()
            }
        );
        model.in_flight.clear();
        assert_eq!(confirmed(&mut model, 'g'), Action::GateRun);
        model.in_flight.clear();
        assert_eq!(confirmed(&mut model, 'p'), promote_all());
        for (key, approve) in [('y', true), ('n', false)] {
            model.in_flight.clear();
            assert_eq!(
                confirmed(&mut model, key),
                Action::Resolve {
                    approval_id: "01JAPPROVAL1".to_string(),
                    agent_id: "worker-b".to_string(),
                    approve,
                }
            );
        }
    }

    #[test]
    fn an_action_in_flight_is_not_sent_twice() {
        let mut model = busy_model();
        confirmed(&mut model, 'g');
        assert_eq!(press(&mut model, &[KeyCode::Char('g'), KeyCode::Enter]), []);
        assert!(model.message.unwrap().text.contains("already running"));
        assert_eq!(model.in_flight.len(), 1);
    }

    #[test]
    fn promote_from_the_dag_offers_the_selected_workspace() {
        let promote = |choice: char| {
            let mut model = busy_model();
            model.focus = Panel::Dag;
            model.move_selection(1);
            assert_eq!(press(&mut model, &chars("p")), []);
            assert!(matches!(model.modal, Some(Modal::PromoteScope { .. })));
            press(&mut model, &[KeyCode::Char(choice), KeyCode::Enter])
        };
        assert_eq!(
            promote('w'),
            [Effect::Run(Action::Promote {
                workspace: Some(("ws-b".to_string(), "tree-b".to_string())),
                target_branch: "main".to_string(),
            })]
        );
        assert_eq!(promote('a'), [Effect::Run(promote_all())]);
    }

    #[test]
    fn promote_keeps_the_branch_that_was_shown() {
        let mut model = busy_model();
        press(&mut model, &chars("p"));
        model.snapshot.promote_target_branch = "other".to_string();
        assert_eq!(
            press(&mut model, &[KeyCode::Enter]),
            [Effect::Run(promote_all())]
        );

        model.snapshot.promote_target_branch = "HEAD".to_string();
        assert_eq!(press(&mut model, &chars("p")), []);
        assert_eq!(model.modal, None);
        assert!(model.message.unwrap().text.contains("--branch"));
    }

    #[test]
    fn enter_confirms_only_as_a_fresh_press() {
        // Too soon after the dialog opened, and a held key never gets through.
        let mut model = busy_model();
        press(&mut model, &chars("g"));
        for wait_ms in [0, 299, 33, 299] {
            assert_eq!(enter_after(&mut model, wait_ms), None);
        }
        assert_eq!(
            enter_after(&mut model, 300),
            Some(Effect::Run(Action::GateRun))
        );

        // Enter held in the compute form: the first repeat may take half a second.
        let mut model = busy_model();
        press(&mut model, &[KeyCode::Char('e'), KeyCode::Enter]);
        assert!(matches!(model.modal, Some(Modal::Confirm(_))));
        for wait_ms in [500, 33, 33] {
            assert_eq!(enter_after(&mut model, wait_ms), None);
        }
        assert!(matches!(
            enter_after(&mut model, 300),
            Some(Effect::Run(Action::Compute { .. }))
        ));

        // A terminal that marks repeats.
        let mut model = busy_model();
        press(&mut model, &chars("g"));
        model.now_ms += 5000;
        let mut repeat = key(KeyCode::Enter);
        repeat.kind = KeyEventKind::Repeat;
        assert_eq!(on_key(&mut model, repeat), None);
        assert!(model.in_flight.is_empty());
    }

    #[test]
    fn pasted_text_only_reaches_the_form() {
        let mut model = busy_model();
        for modal in [None, Some(Modal::Confirm(Action::GateRun))] {
            model.modal = modal.clone();
            on_paste(&mut model, "g\nq\r\n");
            assert_eq!(model.modal, modal);
            assert!(model.in_flight.is_empty());
        }
        model.modal = None;
        press(&mut model, &chars("e"));
        on_paste(&mut model, "-4\r\n\u{1b}x\n");
        match &model.modal {
            Some(Modal::Compute(form)) => assert_eq!(form.model, "haiku-4x"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_burst_of_different_keys_is_a_paste() {
        let keys = |text: &str| -> Vec<KeyEvent> {
            let code = |c| match c {
                '\n' => KeyCode::Enter,
                c => KeyCode::Char(c),
            };
            text.chars().map(|c| key(code(c))).collect()
        };
        let mut detector = PasteDetector::default();
        let paste = |text: &str| vec![Input::Paste(text.to_string())];
        assert_eq!(detector.sort(keys("make\n"), NOW_MS), paste("make\n"));
        // What is left of it, then typing again.
        assert_eq!(detector.sort(keys("g"), NOW_MS + 50), paste("g"));
        let typed = |text: &str| keys(text).into_iter().map(Input::Key).collect::<Vec<_>>();
        assert_eq!(detector.sort(keys("g"), NOW_MS + 200), typed("g"));
        assert_eq!(detector.sort(keys("jk"), NOW_MS + 900), typed("jk"));
        // A held key that piled up.
        assert_eq!(detector.sort(keys("jjjjjj"), NOW_MS + 900), typed("jjjjjj"));

        // Not text, so it works even inside a paste.
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        detector.sort(keys("make"), NOW_MS + 2000);
        assert_eq!(
            detector.sort(vec![ctrl_c], NOW_MS + 2010),
            [Input::Key(ctrl_c)]
        );
    }

    #[test]
    fn an_agent_that_is_only_remembered_cannot_be_acted_on() {
        for action in ['h', 'e', 'a'] {
            let mut model = busy_model();
            model.snapshot.status.agents.pop();
            press(&mut model, &[KeyCode::Down]);
            assert_eq!(press(&mut model, &[KeyCode::Char(action)]), []);
            assert_eq!(model.modal, None);
            let text = model.message.unwrap().text;
            assert!(text.contains("worker-b is not running"), "{text}");
        }
    }

    #[test]
    fn the_compute_form_is_prefilled_and_edits_all_three_fields() {
        let mut model = busy_model();
        press(&mut model, &[KeyCode::Down, KeyCode::Char('e')]);
        // Letters that are commands elsewhere are text here.
        let mut keys = vec![KeyCode::Backspace; 5];
        keys.extend(chars("qhp"));
        keys.push(KeyCode::Tab);
        keys.extend([KeyCode::Right, KeyCode::Right, KeyCode::Left]);
        keys.push(KeyCode::Tab);
        keys.extend(vec![KeyCode::Backspace; 6]);
        keys.extend(chars("agy"));
        assert_eq!(press(&mut model, &keys), []);
        assert_eq!(press(&mut model, &[KeyCode::Enter]), []);
        assert_eq!(
            press(&mut model, &[KeyCode::Enter]),
            [Effect::Run(Action::Compute {
                agent_id: "worker-b".to_string(),
                compute: ComputeProfile {
                    cli: "agy".to_string(),
                    model: "qhp".to_string(),
                    effort: EffortLevel::Medium,
                },
            })]
        );
    }

    #[test]
    fn the_compute_form_rejects_an_empty_model() {
        let mut model = busy_model();
        let mut keys = chars("e");
        keys.extend(vec![KeyCode::Backspace; 10]);
        keys.push(KeyCode::Enter);
        assert_eq!(press(&mut model, &keys), []);
        assert!(matches!(model.modal, Some(Modal::Compute(_))));
        assert!(model.message.is_some());
    }

    #[test]
    fn enter_opens_the_detail_and_fetches_the_full_state() {
        let mut model = busy_model();
        assert_eq!(press(&mut model, &[KeyCode::Enter]), []);
        assert_eq!(model.modal, Some(Modal::Detail { scroll: 0 }));
        press(&mut model, &[KeyCode::Down, KeyCode::Down, KeyCode::Up]);
        assert_eq!(model.modal, Some(Modal::Detail { scroll: 1 }));
        press(&mut model, &[KeyCode::Esc, KeyCode::Tab]);
        assert_eq!(
            press(&mut model, &[KeyCode::Enter]),
            [Effect::FetchState("01JSTATEAAA3".to_string())]
        );
    }

    #[test]
    fn navigation_quit_help_refresh_and_attach() {
        let mut model = busy_model();
        assert_eq!(press(&mut model, &chars("r")), [Effect::Refetch]);
        assert_eq!(
            press(&mut model, &chars("ja")),
            [Effect::Attach("worker-b".to_string())]
        );
        press(&mut model, &[KeyCode::BackTab]);
        assert_eq!(model.focus, Panel::Approvals);
        press(&mut model, &chars("?"));
        assert_eq!(model.modal, Some(Modal::Help));
        assert_eq!(press(&mut model, &chars("q")), [Effect::Quit]);

        for modal in [
            None,
            Some(Modal::Help),
            Some(Modal::Confirm(Action::GateRun)),
        ] {
            model.modal = modal;
            let key = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
            assert_eq!(on_key(&mut model, key), Some(Effect::Quit));
        }
    }

    #[test]
    fn key_releases_and_other_ctrl_keys_do_nothing() {
        let mut model = busy_model();
        let mut release = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE);
        release.kind = KeyEventKind::Release;
        assert_eq!(on_key(&mut model, release), None);
        let ctrl_h = KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL);
        assert_eq!(on_key(&mut model, ctrl_h), None);
        assert_eq!(model.modal, None);
    }

    #[test]
    fn without_agents_and_approvals_the_keys_say_so() {
        for key in ['h', 'e', 'a', 'y', 'n'] {
            let mut model = Model::new(fetched(empty_snapshot()), Connection::Live, NOW_MS);
            assert_eq!(press(&mut model, &[KeyCode::Char(key)]), []);
            assert_eq!(model.modal, None);
            assert!(model.message.unwrap().is_error, "{key}");
        }
    }
}
