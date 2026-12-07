//! `daemon/sessionEnvironment.ts` + `utils/expandEnvVars.ts`: what environment a spawned
//! session gets.

use std::collections::BTreeMap;

pub type Env = BTreeMap<String, String>;

/// Session-scoped keys that must never leak from a long-lived daemon into a new child.
pub const SESSION_SCOPED_ENV_KEYS: &[&str] = &[
    "HAPPY_RECONNECT_SESSION_ID",
    "HAPPY_RECONNECT_ENCRYPTION_KEY",
    "HAPPY_RECONNECT_ENCRYPTION_VARIANT",
    "HAPPY_RECONNECT_SEQ",
    "HAPPY_RECONNECT_METADATA_VERSION",
    "HAPPY_RECONNECT_AGENT_STATE_VERSION",
    "HAPPY_FORKED_FROM_SESSION_ID",
    "HAPPY_FORKED_FROM_MESSAGE_ID",
    "HAPPY_FORK_CLAUDE_SESSION_ID",
    "HAPPY_FORK_CODEX_THREAD_ID",
    "HAPPY_SIDE_CHAT",
    "CODEX_THREAD_ID",
];

/// The current process environment (non-UTF-8 entries dropped).
pub fn process_env() -> Env {
    std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))).collect()
}

/// `sanitizeSessionEnvironment`.
pub fn sanitize(env: &Env) -> Env {
    let mut out = env.clone();
    for k in SESSION_SCOPED_ENV_KEYS {
        out.remove(*k);
    }
    out
}

/// `buildSessionChildEnvironment`: clean ambient + explicit (explicit wins).
pub fn build_child_env(ambient: &Env, explicit: &Env) -> Env {
    let mut out = sanitize(ambient);
    out.extend(explicit.iter().map(|(k, v)| (k.clone(), v.clone())));
    out
}

/// `sessionEnvironmentKeysToUnset`.
pub fn keys_to_unset(explicit: &Env) -> Vec<&'static str> {
    SESSION_SCOPED_ENV_KEYS.iter().copied().filter(|k| !explicit.contains_key(*k)).collect()
}

/// `wrapTmuxCommandWithSessionEnvironmentSanitizer`.
pub fn wrap_tmux_command(command: &str, explicit: &Env) -> String {
    let keys = keys_to_unset(explicit);
    if keys.is_empty() {
        command.to_owned()
    } else {
        format!("unset {}; {command}", keys.join(" "))
    }
}

/// Visit every `${expr}` in `value` (JS `/\$\{([^}]+)\}/g`), replacing it with `f(expr)` or
/// leaving it verbatim when `f` returns `None`.
fn replace_refs(value: &str, mut f: impl FnMut(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        let after = &rest[start + 2..];
        match after.find('}') {
            Some(end) if end > 0 => {
                out.push_str(&rest[..start]);
                let expr = &after[..end];
                match f(expr) {
                    Some(v) => out.push_str(&v),
                    None => out.push_str(&rest[start..start + 2 + end + 1]),
                }
                rest = &after[end + 1..];
            }
            _ => {
                // `${}` or unterminated: not a match at this position; move one char on.
                out.push_str(&rest[..start + 1]);
                rest = &rest[start + 1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// `expandEnvironmentVariables`: `${VAR}` and `${VAR:-default}` from `source`; unresolved
/// references are kept verbatim.
pub fn expand(vars: &Env, source: &Env) -> Env {
    vars.iter()
        .map(|(k, v)| {
            let expanded = replace_refs(v, |expr| {
                let (name, default) = match expr.find(":-") {
                    Some(i) => (&expr[..i], Some(&expr[i + 2..])),
                    None => (expr, None),
                };
                source.get(name).cloned().or_else(|| default.map(str::to_owned))
            });
            (k.clone(), expanded)
        })
        .collect()
}

/// The run.ts fail-fast check after expansion: one message per variable whose value still
/// contains an unresolved `${VAR}` reference.
pub fn unresolved_entries(vars: &Env) -> Vec<String> {
    let mut out = Vec::new();
    for (k, v) in vars {
        if !v.contains("${") {
            continue;
        }
        let mut first = None;
        replace_refs(v, |expr| {
            first.get_or_insert_with(|| expr.to_owned());
            None
        });
        if let Some(expr) = first {
            let missing = expr.split_once(":-").map_or(expr.as_str(), |(n, _)| n);
            out.push(format!("{k} references ${{{missing}}} which is not defined"));
        }
    }
    out
}

/// POSIX single-quote escaping (`shellescape` in run.ts).
pub fn shell_escape(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn sanitize_and_build() {
        let ambient = env(&[("PATH", "/bin"), ("HAPPY_RECONNECT_SESSION_ID", "old"), ("CODEX_THREAD_ID", "t"), ("HAPPY_SIDE_CHAT", "1")]);
        assert_eq!(sanitize(&ambient), env(&[("PATH", "/bin")]));
        let child = build_child_env(&ambient, &env(&[("HAPPY_RECONNECT_SESSION_ID", "new")]));
        assert_eq!(child, env(&[("PATH", "/bin"), ("HAPPY_RECONNECT_SESSION_ID", "new")]));
    }

    #[test]
    fn tmux_wrap_unsets_only_omitted_keys() {
        let explicit = env(&[("HAPPY_SIDE_CHAT", "1")]);
        let w = wrap_tmux_command("happy claude", &explicit);
        assert!(w.starts_with("unset HAPPY_RECONNECT_SESSION_ID "));
        assert!(!w.contains("HAPPY_SIDE_CHAT ") && w.ends_with("CODEX_THREAD_ID; happy claude"));
        let all: Env = SESSION_SCOPED_ENV_KEYS.iter().map(|k| (k.to_string(), "x".to_string())).collect();
        assert_eq!(wrap_tmux_command("c", &all), "c");
    }

    #[test]
    fn expand_vars() {
        let src = env(&[("Z_AI_AUTH_TOKEN", "sk-real"), ("EMPTY", "")]);
        let out = expand(
            &env(&[("A", "${Z_AI_AUTH_TOKEN}"), ("B", "x-${MISSING:-https://d}-y"), ("C", "${NOPE}/${Z_AI_AUTH_TOKEN}"), ("D", "$PLAIN ${} ${EMPTY}")]),
            &src,
        );
        assert_eq!(out["A"], "sk-real");
        assert_eq!(out["B"], "x-https://d-y");
        assert_eq!(out["C"], "${NOPE}/sk-real");
        assert_eq!(out["D"], "$PLAIN ${} ");
        assert_eq!(unresolved_entries(&out), vec!["C references ${NOPE} which is not defined".to_string()]);
        assert_eq!(unresolved_entries(&env(&[("X", "${V:-}")])), vec!["X references ${V} which is not defined".to_string()]);
    }

    #[test]
    fn escape() {
        assert_eq!(shell_escape("it's"), "'it'\\''s'");
    }
}
