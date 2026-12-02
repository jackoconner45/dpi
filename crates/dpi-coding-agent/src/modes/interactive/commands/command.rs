// Which slash command a submitted line names, `setupEditorSubmitHandler`'s branches.
//
// The original recognises a command by an exact string or a prefix plus one space; everything else is a
// prompt. [`parse`] is that table and nothing more: it does not look at the session, run anything or
// decide what a command opens. That belongs to the dispatch in `modes/interactive/commands/mod.rs`, so a
// caller can tell "this line is `/name foo`" from "this line is a prompt" without a session.

/// One recognised command, with the arguments the original slices out of the line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// `/settings`: the settings menu.
    Settings,
    /// `/scoped-models`: the enable/disable models menu.
    ScopedModels,
    /// `/model [query]`: the model selector, or an exact model switch.
    Model {
        /// The text after `/model `, trimmed; `None` when the command had no argument.
        search: Option<String>,
    },
    /// `/thinking [level]`: the thinking-level selector, or one level by name.
    Thinking {
        /// The text after `/thinking `, trimmed; `None` when the command had no argument.
        search: Option<String>,
    },
    /// `/export [path]`: export the session, as HTML unless the path ends in `.jsonl`.
    Export {
        /// The path argument, unquoted and with no trailing text.
        path: Option<String>,
    },
    /// `/import [path]`: import a JSONL session.
    Import {
        /// The path argument, unquoted and with no trailing text.
        path: Option<String>,
    },
    /// `/share`: share the session.
    Share,
    /// `/bug [hint]`: report a bug, with an optional description.
    Bug {
        /// The text after `/bug `, trimmed; `None` when it was empty.
        hint: Option<String>,
    },
    /// `/copy`: copy the last assistant message.
    Copy,
    /// `/name [name]`: show or set the session name.
    Name {
        /// The text after `/name`, trimmed. Empty means "show the current name".
        name: String,
    },
    /// `/session`: session info and statistics.
    Session,
    /// `/changelog`: the changelog entries.
    Changelog,
    /// `/hotkeys`: every keyboard shortcut.
    Hotkeys,
    /// `/fork`: fork from a previous user message.
    Fork,
    /// `/clone`: duplicate the session at its current position.
    Clone,
    /// `/tree`: navigate the session tree.
    Tree,
    /// `/trust`: save the project trust decision.
    Trust,
    /// `/login [provider]`: configure provider authentication.
    Login {
        /// The provider reference after `/login `, trimmed; `None` when the command had no argument.
        provider: Option<String>,
    },
    /// `/logout`: remove stored provider authentication.
    Logout,
    /// `/new`: start a new session.
    New,
    /// `/compact [instructions]`: compact the context, with optional custom instructions.
    Compact {
        /// The text after `/compact `, trimmed; `None` when the command had no argument.
        instructions: Option<String>,
    },
    /// `/reload`: reload settings, resources and extensions.
    Reload,
    /// `/debug`: write a debug dump of the screen and the messages.
    Debug,
    /// `/resume`: resume another session.
    Resume,
    /// `/quit`: leave the interactive mode.
    Quit,
    /// `/arminsayshi`: the easter egg.
    ArminSaysHi,
    /// `/dementedelves`: the other easter egg.
    DementedElves,
    /// `!command` or `!!command`: run a shell command, the second form excluded from the context.
    Bash {
        /// The command, without the leading `!` or `!!`.
        command: String,
        /// Whether the transcript of the command is left out of the model's context.
        exclude_from_context: bool,
    },
}

/// The command a line names, or `None` when the line is a prompt.
///
/// The order is the original's: an exact name first, then the command's argument form. A line that
/// starts with `!` is a bash command only after every slash command has been ruled out, which is why the
/// check is last.
#[must_use]
pub fn parse(text: &str) -> Option<Command> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if text == "/settings" {
        return Some(Command::Settings);
    }
    if text == "/scoped-models" {
        return Some(Command::ScopedModels);
    }
    if text == "/model" || text.starts_with("/model ") {
        return Some(Command::Model {
            search: non_empty(text.strip_prefix("/model ").map(str::trim)),
        });
    }
    if text == "/thinking" || text.starts_with("/thinking ") {
        return Some(Command::Thinking {
            search: non_empty(text.strip_prefix("/thinking ").map(str::trim)),
        });
    }
    if text == "/export" || text.starts_with("/export ") {
        return Some(Command::Export {
            path: path_argument(text, "/export"),
        });
    }
    if text == "/import" || text.starts_with("/import ") {
        return Some(Command::Import {
            path: path_argument(text, "/import"),
        });
    }
    if text == "/share" {
        return Some(Command::Share);
    }
    if text == "/bug" || text.starts_with("/bug ") {
        return Some(Command::Bug {
            hint: non_empty(Some(text["/bug".len()..].trim())),
        });
    }
    if text == "/copy" {
        return Some(Command::Copy);
    }
    if text == "/name" || text.starts_with("/name ") {
        return Some(Command::Name {
            name: text
                .strip_prefix("/name")
                .unwrap_or_default()
                .trim()
                .to_owned(),
        });
    }
    if text == "/session" {
        return Some(Command::Session);
    }
    if text == "/changelog" {
        return Some(Command::Changelog);
    }
    if text == "/hotkeys" {
        return Some(Command::Hotkeys);
    }
    if text == "/fork" {
        return Some(Command::Fork);
    }
    if text == "/clone" {
        return Some(Command::Clone);
    }
    if text == "/tree" {
        return Some(Command::Tree);
    }
    if text == "/trust" {
        return Some(Command::Trust);
    }
    if text == "/login" || text.starts_with("/login ") {
        return Some(Command::Login {
            provider: non_empty(text.strip_prefix("/login ").map(str::trim)),
        });
    }
    if text == "/logout" {
        return Some(Command::Logout);
    }
    if text == "/new" {
        return Some(Command::New);
    }
    if text == "/compact" || text.starts_with("/compact ") {
        return Some(Command::Compact {
            instructions: non_empty(text.strip_prefix("/compact ").map(str::trim)),
        });
    }
    if text == "/reload" {
        return Some(Command::Reload);
    }
    if text == "/debug" {
        return Some(Command::Debug);
    }
    if text == "/resume" {
        return Some(Command::Resume);
    }
    if text == "/quit" {
        return Some(Command::Quit);
    }
    if text == "/arminsayshi" {
        return Some(Command::ArminSaysHi);
    }
    if text == "/dementedelves" {
        return Some(Command::DementedElves);
    }
    if let Some(rest) = text.strip_prefix("!!") {
        return Some(Command::Bash {
            command: rest.trim().to_owned(),
            exclude_from_context: true,
        });
    }
    if let Some(rest) = text.strip_prefix('!') {
        return Some(Command::Bash {
            command: rest.trim().to_owned(),
            exclude_from_context: false,
        });
    }
    None
}

/// `undefined` for a missing or empty argument, which is what every handler treats the two alike as.
fn non_empty(value: Option<&str>) -> Option<String> {
    value.filter(|value| !value.is_empty()).map(str::to_owned)
}

/// `/export`'s and `/import`'s path argument, `getPathCommandArgument`.
///
/// A quoted argument runs to its closing quote, so a path with spaces works; an unquoted one ends at the
/// first whitespace and ignores the rest. An unterminated quote is no argument at all, which is what makes
/// `/export "a b` export to the default path rather than to a path the user did not finish.
#[must_use]
pub fn path_argument(text: &str, command: &str) -> Option<String> {
    let rest = text.strip_prefix(command)?;
    let rest = rest.trim_start();
    let first = rest.chars().next()?;
    if first == '"' || first == '\'' {
        let closing = rest[1..].find(first)?;
        return Some(rest[1..1 + closing].to_owned());
    }
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    Some(rest[..end].to_owned()).filter(|path| !path.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_builtin_command_parses_with_its_arguments() {
        assert_eq!(parse("/settings"), Some(Command::Settings));
        assert_eq!(parse("/scoped-models"), Some(Command::ScopedModels));
        assert_eq!(parse("/model"), Some(Command::Model { search: None }));
        assert_eq!(
            parse("/model haiku"),
            Some(Command::Model {
                search: Some("haiku".to_owned())
            })
        );
        assert_eq!(parse("/model "), Some(Command::Model { search: None }));
        assert_eq!(
            parse("/thinking high"),
            Some(Command::Thinking {
                search: Some("high".to_owned())
            })
        );
        assert_eq!(
            parse("/name My session"),
            Some(Command::Name {
                name: "My session".to_owned()
            })
        );
        assert_eq!(
            parse("/bug it broke"),
            Some(Command::Bug {
                hint: Some("it broke".to_owned())
            })
        );
        assert_eq!(parse("/bug"), Some(Command::Bug { hint: None }));
        assert_eq!(parse("/quit"), Some(Command::Quit));
        assert_eq!(parse("/dementedelves"), Some(Command::DementedElves));
    }

    #[test]
    fn a_path_argument_is_unquoted_or_ends_at_whitespace() {
        assert_eq!(
            parse("/export out/session.html"),
            Some(Command::Export {
                path: Some("out/session.html".to_owned())
            })
        );
        assert_eq!(
            parse("/export \"my sessions/a b.html\" trailing"),
            Some(Command::Export {
                path: Some("my sessions/a b.html".to_owned())
            })
        );
        assert_eq!(
            parse("/export \"unterminated"),
            Some(Command::Export { path: None })
        );
        assert_eq!(parse("/import"), Some(Command::Import { path: None }));
    }

    #[test]
    fn bash_forms_and_prompts_are_told_apart() {
        assert_eq!(
            parse("!ls"),
            Some(Command::Bash {
                command: "ls".to_owned(),
                exclude_from_context: false
            })
        );
        assert_eq!(
            parse("!!ls"),
            Some(Command::Bash {
                command: "ls".to_owned(),
                exclude_from_context: true
            })
        );
        assert_eq!(parse("hello"), None);
        assert_eq!(parse("/notacommand"), None);
        assert_eq!(parse("/skill:review the docs"), None);
        assert_eq!(parse("/"), None);
        assert_eq!(parse("   "), None);
    }
}
