//! `parsers/specialCommands.ts`.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpecialCommand {
    /// `/compact [instructions]` with the trimmed original message.
    Compact(String),
    Clear,
    Mcp,
    Skills,
}

pub fn parse(message: &str) -> Option<SpecialCommand> {
    let t = message.trim();
    if t == "/compact" || t.starts_with("/compact ") {
        return Some(SpecialCommand::Compact(t.to_owned()));
    }
    if t == "/clear" {
        return Some(SpecialCommand::Clear);
    }
    match t.to_lowercase().as_str() {
        "/mcp" => Some(SpecialCommand::Mcp),
        "/skills" => Some(SpecialCommand::Skills),
        _ => None,
    }
}
