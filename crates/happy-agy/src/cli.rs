//! `index.ts` argument handling for `happy agy ...`.

use std::path::PathBuf;

use happy_acp::CommonOptions;

/// Options for [`crate::run_agy`] (`RunAgyOptions` + the `index.ts` flags).
#[derive(Debug, Clone, Default)]
pub struct AgyOptions {
    /// `--verbose`: mirror `[agy] …` debug lines to stdout.
    pub verbose: bool,
    /// `--started-by` goes to `common.started_by`; `common.working_directory` defaults to the cwd
    /// (the agy process cwd and conversation cache key).
    pub common: CommonOptions,
    /// The agy executable. Default: `resolveAgyBin()` (`HAPPY_AGY_PATH` > PATH > `~/.local/bin`).
    pub agy_bin: Option<String>,
    /// agy's per-cwd conversation cache. Default:
    /// `~/.gemini/antigravity-cli/cache/last_conversations.json`.
    pub conversations_cache: Option<PathBuf>,
    /// `--print-timeout` value. Default: `10m`.
    pub print_timeout: Option<String>,
}

/// `parse_agy_args(args)`: `args` are the arguments after `agy`. Only `--started-by <v>` and
/// `--verbose` are interpreted (like `index.ts`); everything else (e.g. the daemon's
/// `--happy-starting-mode remote`) is ignored. Never fails today.
pub fn parse_agy_args(args: &[String]) -> Result<AgyOptions, String> {
    let mut o = AgyOptions::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--started-by" => {
                i += 1;
                o.common.started_by = args.get(i).cloned();
            }
            "--verbose" => o.verbose = true,
            _ => {}
        }
        i += 1;
    }
    Ok(o)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn parse() {
        let o = parse_agy_args(&a(&[
            "--happy-starting-mode",
            "remote",
            "--started-by",
            "daemon",
            "--verbose",
        ]))
        .unwrap();
        assert_eq!(o.common.started_by.as_deref(), Some("daemon"));
        assert!(o.verbose);
        let o = parse_agy_args(&a(&["--started-by"])).unwrap();
        assert_eq!(o.common.started_by, None);
        assert!(!parse_agy_args(&[]).unwrap().verbose);
    }
}
