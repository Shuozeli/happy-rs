//! `agy/cliArgs.ts`: the argv of one `agy --print` invocation.

/// Happy permission modes that map to `--dangerously-skip-permissions`; everything else uses
/// `--sandbox` (agy's own settings.json governs; print mode cannot prompt per tool).
pub const SKIP_PERMISSION_MODES: [&str; 4] =
    ["yolo", "safe-yolo", "bypassPermissions", "acceptEdits"];

/// `BuildAgyArgsOptions`.
#[derive(Debug, Clone, Default)]
pub struct BuildAgyArgsOptions<'a> {
    pub prompt: &'a str,
    pub model: Option<&'a str>,
    pub conversation_id: Option<&'a str>,
    pub permission_mode: &'a str,
    pub add_dirs: &'a [String],
    pub print_timeout: Option<&'a str>,
}

/// `buildAgyArgs(opts)`: `[--conversation id] [--model m] (--dangerously-skip-permissions |
/// --sandbox) [--add-dir d]... [--print-timeout t] --print <prompt>` (prompt last). Empty
/// strings count as absent (JS truthiness).
pub fn build_agy_args(o: &BuildAgyArgsOptions<'_>) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(c) = o.conversation_id.filter(|c| !c.is_empty()) {
        args.extend(["--conversation".to_owned(), c.to_owned()]);
    }
    if let Some(m) = o.model.filter(|m| !m.is_empty()) {
        args.extend(["--model".to_owned(), m.to_owned()]);
    }
    if SKIP_PERMISSION_MODES.contains(&o.permission_mode) {
        args.push("--dangerously-skip-permissions".into());
    } else {
        args.push("--sandbox".into());
    }
    for d in o.add_dirs {
        args.extend(["--add-dir".to_owned(), d.clone()]);
    }
    if let Some(t) = o.print_timeout.filter(|t| !t.is_empty()) {
        args.extend(["--print-timeout".to_owned(), t.to_owned()]);
    }
    args.extend(["--print".to_owned(), o.prompt.to_owned()]);
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base<'a>(prompt: &'a str, mode: &'a str) -> BuildAgyArgsOptions<'a> {
        BuildAgyArgsOptions {
            prompt,
            permission_mode: mode,
            ..Default::default()
        }
    }

    #[test]
    fn sandbox_and_prompt_last() {
        let a = build_agy_args(&base("hello world", "default"));
        assert!(a.contains(&"--sandbox".into()));
        assert!(!a.contains(&"--dangerously-skip-permissions".into()));
        assert_eq!(&a[a.len() - 2..], ["--print", "hello world"]);
    }

    #[test]
    fn skip_modes() {
        for m in SKIP_PERMISSION_MODES {
            let a = build_agy_args(&base("p", m));
            assert!(a.contains(&"--dangerously-skip-permissions".into()));
            assert!(!a.contains(&"--sandbox".into()));
        }
    }

    #[test]
    fn model_conversation_dirs_timeout() {
        let dirs = vec!["/a".to_owned(), "/b".to_owned()];
        let a = build_agy_args(&BuildAgyArgsOptions {
            prompt: "p",
            model: Some("Gemini 3.1 Pro (High)"),
            conversation_id: Some("cid-123"),
            permission_mode: "default",
            add_dirs: &dirs,
            print_timeout: Some("10m"),
        });
        assert_eq!(
            a,
            [
                "--conversation",
                "cid-123",
                "--model",
                "Gemini 3.1 Pro (High)",
                "--sandbox",
                "--add-dir",
                "/a",
                "--add-dir",
                "/b",
                "--print-timeout",
                "10m",
                "--print",
                "p"
            ]
        );
        assert!(!build_agy_args(&base("p", "default")).contains(&"--conversation".into()));
    }
}
