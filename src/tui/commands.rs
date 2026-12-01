#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UiMode {
    Basic,
    #[default]
    Stateless,
    Hybrid,
}

impl UiMode {
    pub fn as_str(self) -> &'static str {
        match self {
            UiMode::Basic => "basic",
            UiMode::Stateless => "stateless",
            UiMode::Hybrid => "hybrid",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "basic" | "baseline" => Some(UiMode::Basic),
            "stateless" => Some(UiMode::Stateless),
            "hybrid" => Some(UiMode::Hybrid),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashCommand {
    Mode(UiMode),
    ToggleStructured,
    Model {
        provider: Option<String>,
        model: String,
    },
    SelectModel,
    Undo,
    Clear,
    Help,
    Quit,
    Message(String),
    Invalid(String),
}

pub fn parse(input: &str) -> SlashCommand {
    let trimmed = input.trim();
    if !trimmed.starts_with('/') {
        return SlashCommand::Message(trimmed.to_string());
    }
    let body = trimmed.trim_start_matches('/');
    let mut parts = body.splitn(2, char::is_whitespace);
    let name = parts.next().unwrap_or_default().to_ascii_lowercase();
    let rest = parts.next().unwrap_or_default().trim().to_string();

    match name.as_str() {
        "mode" => match UiMode::parse(&rest) {
            Some(mode) => SlashCommand::Mode(mode),
            None => SlashCommand::Invalid(format!(
                "usage: /mode basic|stateless|hybrid (got `{rest}`)"
            )),
        },
        "structured" => SlashCommand::ToggleStructured,
        "model" => {
            if rest.is_empty() {
                return SlashCommand::SelectModel;
            }
            match rest.split_once('/') {
                Some((provider, model)) if !model.trim().is_empty() => SlashCommand::Model {
                    provider: Some(provider.trim().to_string()),
                    model: model.trim().to_string(),
                },
                _ => SlashCommand::Model {
                    provider: None,
                    model: rest,
                },
            }
        }
        "undo" => SlashCommand::Undo,
        "clear" => SlashCommand::Clear,
        "help" | "?" => SlashCommand::Help,
        "quit" | "q" | "exit" => SlashCommand::Quit,
        other => SlashCommand::Invalid(format!("unknown command `/{other}` (try /help)")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_slash_command_parser() {
        assert_eq!(
            parse("/mode stateless"),
            SlashCommand::Mode(UiMode::Stateless)
        );
        assert_eq!(
            parse("  /mode HYBRID  "),
            SlashCommand::Mode(UiMode::Hybrid)
        );
        assert_eq!(parse("/mode basic"), SlashCommand::Mode(UiMode::Basic));
        assert_eq!(parse("/structured"), SlashCommand::ToggleStructured);
        assert_eq!(parse("/undo"), SlashCommand::Undo);
        assert_eq!(parse("/clear"), SlashCommand::Clear);
        assert_eq!(parse("/help"), SlashCommand::Help);
        assert_eq!(parse("/quit"), SlashCommand::Quit);
        assert_eq!(parse("/model"), SlashCommand::SelectModel);
        assert_eq!(
            parse("/model ollama/llama3"),
            SlashCommand::Model {
                provider: Some("ollama".to_string()),
                model: "llama3".to_string()
            }
        );
        assert_eq!(
            parse("/model gpt-4o-mini"),
            SlashCommand::Model {
                provider: None,
                model: "gpt-4o-mini".to_string()
            }
        );
        assert_eq!(
            parse("fix the typo in foo.txt"),
            SlashCommand::Message("fix the typo in foo.txt".to_string())
        );
        assert!(matches!(parse("/mode turbo"), SlashCommand::Invalid(_)));
        assert!(matches!(parse("/nope"), SlashCommand::Invalid(_)));
    }
}
