use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
};

use serde::Serialize;

use crate::{
    AgentHome, Diagnostic, Scope, frontmatter,
    fs_util::{PathState, path_state, sorted_visible_entries},
    project::ProjectHome,
};

pub const COMMAND_FILE_EXTENSION: &str = "md";
pub const COMMAND_NAMESPACE_SEPARATOR: char = ':';

const AGENTS_DIRECTORY: &str = ".agents";
const COMMANDS_DIRECTORY: &str = "commands";
const DESCRIPTION_KEY: &str = "description";
const ARGUMENT_HINT_KEY: &str = "argument-hint";
const ARGUMENT_SIGIL: char = '$';
const ALL_ARGUMENTS: &str = "ARGUMENTS";
const POSITIONAL_MARKS: [char; 9] = ['1', '2', '3', '4', '5', '6', '7', '8', '9'];
const UNPLACED_ARGUMENTS: &str = "\n\nARGUMENTS: ";
const SHELL_OPEN: &str = "!`";
const SHELL_CLOSE: char = '`';
const FILE_SIGIL: char = '@';
const TRAILING_PUNCTUATION: [char; 11] = ['.', ',', ';', ':', '!', '?', ')', ']', '}', '"', '\''];

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CommandRoot {
    pub path: PathBuf,
    pub scope: Scope,
}

impl CommandRoot {
    pub(crate) const fn new(path: PathBuf, scope: Scope) -> Self {
        Self { path, scope }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CommandEntry {
    pub name: String,
    pub path: PathBuf,
    pub canonical_path: PathBuf,
    pub root: CommandRoot,
    pub description: Option<String>,
    pub argument_hint: Option<String>,
    pub template: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub enum CommandPart {
    Text(String),
    Shell(String),
    File(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct CommandSet {
    pub commands: Vec<CommandEntry>,
    pub shadowed: Vec<CommandEntry>,
    pub diagnostics: Vec<Diagnostic>,
}

impl CommandSet {
    pub fn get(&self, name: &str) -> Option<&CommandEntry> {
        self.commands.iter().find(|command| command.name == name)
    }
}

impl CommandEntry {
    pub fn takes_arguments(&self) -> bool {
        self.argument_hint.is_some() || substitute(&self.template, "").1
    }

    pub fn expand(&self, arguments: &str) -> Vec<CommandPart> {
        let (mut text, placed) = substitute(&self.template, arguments);
        if !placed && !arguments.is_empty() {
            text.push_str(UNPLACED_ARGUMENTS);
            text.push_str(arguments);
        }
        command_parts(&text)
    }
}

fn substitute(template: &str, arguments: &str) -> (String, bool) {
    let positional = arguments.split_whitespace().collect::<Vec<_>>();
    let mut text = String::with_capacity(template.len() + arguments.len());
    let mut placed = false;
    let mut rest = template;
    while let Some(at) = rest.find(ARGUMENT_SIGIL) {
        text.push_str(&rest[..at]);
        let after = &rest[at + ARGUMENT_SIGIL.len_utf8()..];
        if let Some(tail) = after.strip_prefix(ALL_ARGUMENTS) {
            text.push_str(arguments);
            placed = true;
            rest = tail;
            continue;
        }
        let position = after
            .chars()
            .next()
            .and_then(|mark| POSITIONAL_MARKS.iter().position(|known| *known == mark));
        match position {
            Some(position) => {
                text.push_str(positional.get(position).copied().unwrap_or_default());
                placed = true;
                rest = &after[POSITIONAL_MARKS[position].len_utf8()..];
            }
            None => {
                text.push(ARGUMENT_SIGIL);
                rest = after;
            }
        }
    }
    text.push_str(rest);
    (text, placed)
}

fn command_parts(text: &str) -> Vec<CommandPart> {
    let mut parts = Vec::new();
    let mut literal = String::new();
    let mut rest = text;
    let mut word_start = true;
    while let Some(next) = rest.chars().next() {
        if let Some(after) = rest.strip_prefix(SHELL_OPEN)
            && let Some(end) = after.find(SHELL_CLOSE).filter(|end| *end > 0)
        {
            flush(&mut parts, &mut literal);
            parts.push(CommandPart::Shell(after[..end].to_owned()));
            rest = &after[end + SHELL_CLOSE.len_utf8()..];
            word_start = false;
            continue;
        }
        if next == FILE_SIGIL && word_start {
            let after = &rest[FILE_SIGIL.len_utf8()..];
            let token = &after[..after.find(char::is_whitespace).unwrap_or(after.len())];
            let path = token.trim_end_matches(TRAILING_PUNCTUATION);
            if !path.is_empty() {
                flush(&mut parts, &mut literal);
                parts.push(CommandPart::File(path.to_owned()));
                rest = &after[path.len()..];
                word_start = false;
                continue;
            }
        }
        literal.push(next);
        word_start = next.is_whitespace();
        rest = &rest[next.len_utf8()..];
    }
    flush(&mut parts, &mut literal);
    parts
}

fn flush(parts: &mut Vec<CommandPart>, literal: &mut String) {
    if !literal.is_empty() {
        parts.push(CommandPart::Text(std::mem::take(literal)));
    }
}

pub fn resolve_commands(roots: &[CommandRoot]) -> CommandSet {
    let mut set = CommandSet::default();
    let mut winners: BTreeMap<String, CommandEntry> = BTreeMap::new();
    let mut seen_files: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    for root in roots {
        for entry in scan_root(root, &mut set.diagnostics) {
            if let Some(first) = seen_files.get(&entry.canonical_path) {
                set.diagnostics.push(Diagnostic::info(
                    &entry.path,
                    format!("same command file as {}; listed once", first.display()),
                ));
                continue;
            }
            seen_files.insert(entry.canonical_path.clone(), entry.path.clone());
            if let Some(winner) = winners.get(&entry.name) {
                set.diagnostics.push(Diagnostic::info(
                    &entry.path,
                    format!(
                        "command /{} shadowed by {}",
                        entry.name,
                        winner.path.display()
                    ),
                ));
                set.shadowed.push(entry);
            } else {
                winners.insert(entry.name.clone(), entry);
            }
        }
    }
    set.commands = winners.into_values().collect();
    set
}

fn scan_root(root: &CommandRoot, diagnostics: &mut Vec<Diagnostic>) -> Vec<CommandEntry> {
    let canonical = match path_state(&root.path) {
        Ok(PathState::Dir { canonical }) => canonical,
        Ok(PathState::Absent) => return Vec::new(),
        Ok(PathState::Dangling) => {
            diagnostics.push(Diagnostic::warning(
                &root.path,
                "dangling commands root ignored",
            ));
            return Vec::new();
        }
        Ok(_) => {
            diagnostics.push(Diagnostic::warning(
                &root.path,
                "commands root is not a directory",
            ));
            return Vec::new();
        }
        Err(error) => {
            diagnostics.push(Diagnostic::warning(
                &root.path,
                format!("unreadable: {error}"),
            ));
            return Vec::new();
        }
    };
    let mut visited = BTreeSet::from([canonical]);
    let mut pending = vec![(root.path.clone(), String::new())];
    let mut commands = Vec::new();
    while let Some((dir, namespace)) = pending.pop() {
        let entries = match sorted_visible_entries(&dir, usize::MAX) {
            Ok((entries, truncated)) => {
                assert!(!truncated, "an uncapped listing is never truncated");
                entries
            }
            Err(error) => {
                diagnostics.push(Diagnostic::warning(&dir, format!("unreadable: {error}")));
                continue;
            }
        };
        for path in entries {
            match path_state(&path) {
                Ok(PathState::Dir { canonical }) => {
                    let Some(segment) = segment(&path, path.file_name(), diagnostics) else {
                        continue;
                    };
                    if !visited.insert(canonical) {
                        diagnostics.push(Diagnostic::info(
                            &path,
                            "folder already scanned through another path; listed once",
                        ));
                        continue;
                    }
                    let namespace = format!("{namespace}{segment}{COMMAND_NAMESPACE_SEPARATOR}");
                    pending.push((path, namespace));
                }
                Ok(PathState::File { canonical }) => {
                    if path.extension().and_then(OsStr::to_str) != Some(COMMAND_FILE_EXTENSION) {
                        diagnostics.push(Diagnostic::info(
                            &path,
                            format!("not a .{COMMAND_FILE_EXTENSION} file; ignored"),
                        ));
                        continue;
                    }
                    let Some(segment) = segment(&path, path.file_stem(), diagnostics) else {
                        continue;
                    };
                    let name = format!("{namespace}{segment}");
                    if let Some(entry) = load(root, path, canonical, name, diagnostics) {
                        commands.push(entry);
                    }
                }
                Ok(PathState::Dangling) => {
                    diagnostics.push(Diagnostic::warning(&path, "dangling symlink ignored"));
                }
                Ok(PathState::Absent) => {}
                Ok(PathState::Other) => {
                    diagnostics.push(Diagnostic::info(&path, "not a file or folder; ignored"));
                }
                Err(error) => {
                    diagnostics.push(Diagnostic::warning(&path, format!("unreadable: {error}")));
                }
            }
        }
    }
    commands
}

fn segment(path: &Path, name: Option<&OsStr>, diagnostics: &mut Vec<Diagnostic>) -> Option<String> {
    let Some(name) = name.and_then(OsStr::to_str) else {
        diagnostics.push(Diagnostic::warning(path, "non-UTF-8 command name ignored"));
        return None;
    };
    if name.is_empty()
        || name
            .chars()
            .any(|letter| letter.is_whitespace() || letter == COMMAND_NAMESPACE_SEPARATOR)
    {
        diagnostics.push(Diagnostic::warning(
            path,
            format!(
                "command name {name:?} is empty or holds whitespace or {COMMAND_NAMESPACE_SEPARATOR:?}; ignored"
            ),
        ));
        return None;
    }
    Some(name.to_owned())
}

fn load(
    root: &CommandRoot,
    path: PathBuf,
    canonical_path: PathBuf,
    name: String,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<CommandEntry> {
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            diagnostics.push(Diagnostic::warning(&path, "not UTF-8 text; ignored"));
            return None;
        }
        Err(error) => {
            diagnostics.push(Diagnostic::warning(&path, format!("unreadable: {error}")));
            return None;
        }
    };
    let frontmatter = frontmatter::split(&path, &text, diagnostics)?;
    let mut description: Option<String> = None;
    let mut argument_hint: Option<String> = None;
    for field in frontmatter.fields {
        let slot = match field.key {
            DESCRIPTION_KEY => &mut description,
            ARGUMENT_HINT_KEY => &mut argument_hint,
            other => {
                diagnostics.push(Diagnostic::info(
                    &path,
                    format!("frontmatter key {other} is not supported; ignored"),
                ));
                continue;
            }
        };
        if slot.is_some() {
            diagnostics.push(Diagnostic::warning(
                &path,
                format!(
                    "frontmatter key {} repeats on line {}; the first is used",
                    field.key, field.line
                ),
            ));
            continue;
        }
        *slot = Some(field.value.to_owned());
    }
    let template = frontmatter.body.trim();
    if template.is_empty() {
        diagnostics.push(Diagnostic::warning(
            &path,
            "no prompt after the frontmatter; ignored",
        ));
        return None;
    }
    Some(CommandEntry {
        name,
        path,
        canonical_path,
        root: root.clone(),
        description: description.filter(|text| !text.is_empty()),
        argument_hint: argument_hint.filter(|text| !text.is_empty()),
        template: template.to_owned(),
    })
}

impl ProjectHome {
    pub fn command_roots(&self) -> Vec<CommandRoot> {
        self.directories()
            .into_iter()
            .rev()
            .map(|directory| {
                CommandRoot::new(
                    directory.join(AGENTS_DIRECTORY).join(COMMANDS_DIRECTORY),
                    Scope::Project,
                )
            })
            .collect()
    }
}

impl AgentHome {
    pub fn command_roots(&self) -> Vec<CommandRoot> {
        let mut roots = vec![CommandRoot::new(
            self.nanocode_home().join(COMMANDS_DIRECTORY),
            Scope::User,
        )];
        if let Some(user) = self.user_home() {
            roots.push(CommandRoot::new(
                user.join(AGENTS_DIRECTORY).join(COMMANDS_DIRECTORY),
                Scope::User,
            ));
        }
        roots
    }

    pub fn commands(&self) -> CommandSet {
        resolve_commands(&self.command_roots())
    }

    pub fn command_roots_for(&self, project: &ProjectHome) -> Vec<CommandRoot> {
        let mut roots = self.command_roots();
        roots.extend(project.command_roots());
        roots
    }

    pub fn commands_for(&self, project: &ProjectHome) -> CommandSet {
        resolve_commands(&self.command_roots_for(project))
    }
}
