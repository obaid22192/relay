//! Opt-in permission modes, passed to the CLIs through `SpawnConfig::extra_args`.
//!
//! Relay passes no mode flag by itself (a confined `agy` agent gets `accept-edits` in its session
//! settings, and `auto` is not passed to it). The two CLIs name both the flag and its values differently, so
//! a handoff to the other CLI has to translate a mode the user chose.

use rly_core::{Result, RlyError};
use tracing::warn;

/// Modes both CLIs know, as `(claude, agy)` values.
const SHARED_MODES: &[(&str, &str)] = &[
    ("acceptEdits", "accept-edits"),
    ("auto", "auto"),
    ("plan", "plan"),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Vendor {
    Claude,
    Agy,
}

impl Vendor {
    fn of(cli: &str) -> Option<Self> {
        match cli.trim().to_ascii_lowercase().as_str() {
            "claude" | "claude-code" => Some(Self::Claude),
            "agy" | "antigravity" => Some(Self::Agy),
            _ => None,
        }
    }

    fn flag(self) -> &'static str {
        match self {
            Self::Claude => "--permission-mode",
            Self::Agy => "--mode",
        }
    }

    fn value(self, mode: &(&'static str, &'static str)) -> &'static str {
        match self {
            Self::Claude => mode.0,
            Self::Agy => mode.1,
        }
    }
}

/// `extra_args` that start `cli` in permission mode `mode` (`accept-edits`, `auto` or `plan`).
pub fn permission_mode_args(cli: &str, mode: &str) -> Result<Vec<String>> {
    let vendor = Vendor::of(cli).ok_or_else(|| {
        RlyError::InvalidArgument(format!(
            "`{cli}` has no permission mode known to Relay (only claude and agy do)"
        ))
    })?;
    let shared = SHARED_MODES
        .iter()
        .find(|known| known.1 == mode)
        .ok_or_else(|| RlyError::InvalidArgument(format!("unknown permission mode `{mode}`")))?;
    Ok(vec![
        vendor.flag().to_string(),
        vendor.value(shared).to_string(),
    ])
}

/// Carry `args` over from CLI `from` to CLI `to`, translating the permission mode. A mode without
/// an equivalent is dropped, which leaves the agent with fewer permissions, never more.
pub(crate) fn carry_extra_args(args: &[String], from: &str, to: &str) -> Vec<String> {
    let (from, to) = (Vendor::of(from), Vendor::of(to));
    let Some(source) = from.filter(|_| from != to) else {
        return args.to_vec();
    };
    let flag = source.flag();
    let mut carried = Vec::with_capacity(args.len());
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let value = if arg == flag {
            rest.next().map(String::as_str)
        } else if let Some(value) = arg.strip_prefix(flag).and_then(|v| v.strip_prefix('=')) {
            Some(value)
        } else {
            carried.push(arg.clone());
            continue;
        };
        let shared = SHARED_MODES
            .iter()
            .find(|known| Some(source.value(known)) == value);
        match (shared, to) {
            (Some(shared), Some(to)) => {
                carried.extend([to.flag().to_string(), to.value(shared).to_string()]);
            }
            _ => warn!(
                mode = value.unwrap_or_default(),
                "permission mode has no equivalent in the new CLI and is dropped"
            ),
        }
    }
    carried
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn modes_use_each_clis_own_flag() {
        assert_eq!(
            permission_mode_args("claude", "accept-edits").unwrap(),
            ["--permission-mode", "acceptEdits"]
        );
        assert_eq!(
            permission_mode_args("agy", "accept-edits").unwrap(),
            ["--mode", "accept-edits"]
        );
        assert!(permission_mode_args("codex", "accept-edits").is_err());
        assert!(permission_mode_args("claude", "bypassPermissions").is_err());
    }

    #[test]
    fn a_handoff_translates_shared_modes_and_drops_the_rest() {
        let claude = strings(&["--foo", "--permission-mode", "acceptEdits", "--bar"]);
        let agy = strings(&["--foo", "--mode", "accept-edits", "--bar"]);
        assert_eq!(carry_extra_args(&claude, "claude", "agy"), agy);
        assert_eq!(carry_extra_args(&agy, "agy", "claude"), claude);
        assert_eq!(carry_extra_args(&claude, "claude", "claude-code"), claude);
        assert_eq!(
            carry_extra_args(&strings(&["--permission-mode=plan"]), "claude", "agy"),
            ["--mode", "plan"]
        );
        for dropped in ["bypassPermissions", "dontAsk"] {
            let args = strings(&["--permission-mode", dropped, "--bar"]);
            assert_eq!(carry_extra_args(&args, "claude", "agy"), ["--bar"]);
        }
        assert_eq!(
            carry_extra_args(&claude, "claude", "codex"),
            ["--foo", "--bar"]
        );
    }
}
