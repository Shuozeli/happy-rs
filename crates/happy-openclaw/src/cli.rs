//! `index.ts` argument handling for `happy openclaw ...`.

use std::path::PathBuf;

use happy_acp::CommonOptions;

/// Options for [`crate::run_openclaw`] (`RunOpenClawOptions` + the `index.ts` flags).
#[derive(Debug, Clone, Default)]
pub struct OpenClawOptions {
    /// `--verbose`: mirror `[openclaw] …` debug lines to stdout.
    pub verbose: bool,
    /// `--gateway-url` (else `OPENCLAW_GATEWAY_URL`, else `openclaw status --json` /
    /// `openclaw config get gateway.port`).
    pub gateway_url: Option<String>,
    /// `--gateway-token` (else `OPENCLAW_GATEWAY_TOKEN`, else `gateway.auth.token` of the
    /// openclaw config file).
    pub gateway_token: Option<String>,
    /// `--gateway-password` (else `OPENCLAW_GATEWAY_PASSWORD`).
    pub gateway_password: Option<String>,
    /// `--started-by` goes to `common.started_by`; `common.working_directory` defaults to the cwd.
    pub common: CommonOptions,
    /// Directory holding `openclaw/device-identity.json` (TS: `os.homedir()`). Default: home.
    pub identity_home: Option<PathBuf>,
    /// The `openclaw` executable used for gateway auto-detection. Default: `openclaw` on PATH.
    pub openclaw_bin: Option<String>,
}

/// `parse_openclaw_args(args)`: `args` are the arguments after `openclaw`. Like `index.ts`,
/// `--started-by <v>`, `--verbose`, `--gateway-url <v>`, `--gateway-token <v>` and
/// `--gateway-password <v>` are interpreted (a missing value is `undefined`); everything else
/// (e.g. the daemon's `--happy-starting-mode remote`) is ignored. Never fails today; the
/// `Result` matches the other agents' parsers.
pub fn parse_openclaw_args(args: &[String]) -> Result<OpenClawOptions, String> {
    let mut o = OpenClawOptions::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--started-by" => {
                i += 1;
                o.common.started_by = args.get(i).cloned();
            }
            "--verbose" => o.verbose = true,
            "--gateway-url" => {
                i += 1;
                o.gateway_url = args.get(i).cloned();
            }
            "--gateway-token" => {
                i += 1;
                o.gateway_token = args.get(i).cloned();
            }
            "--gateway-password" => {
                i += 1;
                o.gateway_password = args.get(i).cloned();
            }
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
        let o = parse_openclaw_args(&a(&[
            "--happy-starting-mode",
            "remote",
            "--started-by",
            "daemon",
            "--verbose",
            "--gateway-url",
            "ws://h:1",
            "--gateway-token",
            "t",
            "--gateway-password",
            "p",
        ]))
        .unwrap();
        assert_eq!(o.common.started_by.as_deref(), Some("daemon"));
        assert!(o.verbose);
        assert_eq!(o.gateway_url.as_deref(), Some("ws://h:1"));
        assert_eq!(o.gateway_token.as_deref(), Some("t"));
        assert_eq!(o.gateway_password.as_deref(), Some("p"));
        let o = parse_openclaw_args(&a(&["--gateway-url"])).unwrap();
        assert_eq!(o.gateway_url, None);
        let o = parse_openclaw_args(&[]).unwrap();
        assert!(!o.verbose && o.common.started_by.is_none());
        // A flag value is consumed even when it looks like a flag (TS `args[++i]`).
        let o = parse_openclaw_args(&a(&["--started-by", "--verbose"])).unwrap();
        assert_eq!(o.common.started_by.as_deref(), Some("--verbose"));
        assert!(!o.verbose);
    }
}
