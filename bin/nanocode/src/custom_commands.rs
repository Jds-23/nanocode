use std::path::{Path, PathBuf};

use nanocode_home::{CommandEntry, CommandPart, CommandSet, Level, Scope};
use nanocode_tui::{
    picker::{Picker, PickerItem},
    transcript::{CellKind, NoticeLevel, ToolBody, ToolCell, ToolStatus},
};

use crate::{
    app::{App, AppEvent, Overlay, PickerPurpose},
    extras::{SHELL_OUTPUT_BYTES, SHELL_TIMEOUT, Shell},
    slash::HelpEntry,
};

const SECTION: &str = "Custom commands";
const ROOTS_HINT: &str =
    "add .md files to ~/.nanocode/commands, ~/.agents/commands or a project's .agents/commands";

pub struct Expanded {
    index: usize,
    name: String,
    queue: bool,
    expansion: Expansion,
}

enum Expansion {
    Prompt {
        prompt: String,
        steps: Vec<String>,
        failures: usize,
        exit_code: Option<i32>,
    },
    Refused(Vec<String>),
}

struct Ran {
    text: String,
    step: String,
    failed: bool,
    exit_code: Option<i32>,
}

impl App {
    fn custom_commands(&self) -> Result<CommandSet, String> {
        let home = nanocode_home::AgentHome::from_env()
            .map_err(|error| format!("custom commands: {error}"))?;
        Ok(home.commands_for(&home.project(&self.host.config.workspace)))
    }

    fn shown(&self, path: &Path) -> String {
        if let Ok(relative) = path.strip_prefix(&self.host.config.workspace) {
            return relative.display().to_string();
        }
        let home = nanocode_home::AgentHome::from_env().ok();
        match home
            .as_ref()
            .and_then(nanocode_home::AgentHome::user_home)
            .and_then(|user| path.strip_prefix(user).ok())
        {
            Some(relative) => format!("~/{}", relative.display()),
            None => path.display().to_string(),
        }
    }

    fn runnable(&self, set: CommandSet) -> Vec<CommandEntry> {
        let extra = self.host.config.clients.panel_command();
        set.commands
            .into_iter()
            .filter(|entry| !crate::commands::is_builtin(&entry.name, extra))
            .collect()
    }

    pub(crate) fn refresh_custom_commands(&mut self) {
        if !self.composer.text().starts_with('/') {
            self.slash.custom_commands = None;
            return;
        }
        if self.slash.custom_commands.is_some() {
            return;
        }
        let listed = match self.custom_commands() {
            Ok(set) => self.runnable(set),
            Err(error) => {
                self.flash(error);
                Vec::new()
            }
        };
        self.slash.custom_commands = Some(listed);
    }

    pub(crate) fn custom_command(&mut self, name: &str, argument: &str, queue: bool) {
        let extra = self.host.config.clients.panel_command();
        let scanned = match crate::commands::is_builtin(name, extra) {
            true => Ok(CommandSet::default()),
            false => self.custom_commands(),
        };
        let mut runnable = match scanned {
            Ok(set) => self.runnable(set),
            Err(error) => {
                self.notice(NoticeLevel::Error, error);
                Vec::new()
            }
        };
        if let Some(position) = runnable.iter().position(|entry| entry.name == name) {
            let entry = runnable.swap_remove(position);
            self.expand_custom_command(entry, argument, queue);
            return;
        }
        let custom = runnable
            .into_iter()
            .map(|entry| entry.name)
            .collect::<Vec<_>>();
        self.notice(
            NoticeLevel::Warning,
            match crate::commands::closest(name, extra, &custom) {
                Some(command) => format!("unknown command /{name}; did you mean {command}?"),
                None => format!("unknown command /{name}; try /help"),
            },
        );
    }

    fn expand_custom_command(&mut self, entry: CommandEntry, argument: &str, queue: bool) {
        let _span = nanocode_trace::info_span!(target: "nanocode", "nc.action", action.name = "custom_command", session.id = self.agent.as_ref().map(|agent| agent.session_id())).entered();
        let name = format!("/{}", entry.name);
        let mut cell = ToolCell::new(self.local_id_pub("command"), name.clone());
        cell.title = argument.to_owned();
        cell.details = vec![self.shown(&entry.path)];
        cell.output_body = ToolBody::Text;
        let index = self.transcript.push(CellKind::Tool(cell));
        self.transcript.scroll_to_bottom();
        let parts = entry.expand(argument);
        let workspace = self.host.config.workspace.clone();
        let tx = self.tx.clone();
        let task = nanocode_platform::spawn_task(async move {
            let expansion = expand(workspace, parts).await;
            drop(tx.send(AppEvent::CustomCommand(Expanded {
                index,
                name,
                queue,
                expansion,
            })));
        });
        self.shells.push(Shell {
            index,
            started: std::time::Instant::now(),
            pending: Vec::new(),
            task: task.abort_handle(),
        });
    }

    pub(crate) fn custom_command_expanded(&mut self, expanded: Expanded) {
        let Some(position) = self
            .shells
            .iter()
            .position(|shell| shell.index == expanded.index)
        else {
            return;
        };
        let shell = self.shells.swap_remove(position);
        let duration = shell.started.elapsed();
        let Expanded {
            index,
            name,
            queue,
            expansion,
        } = expanded;
        let (status, output, exit_code, prompt) = match expansion {
            Expansion::Refused(reasons) => {
                self.notice(
                    NoticeLevel::Error,
                    format!("{name} sent nothing: {}", reasons.join("; ")),
                );
                (ToolStatus::Failed, reasons, None, None)
            }
            Expansion::Prompt { prompt, steps, .. } if prompt.trim().is_empty() => {
                let reason = "expanded to an empty prompt; nothing sent".to_owned();
                self.notice(NoticeLevel::Error, format!("{name} {reason}"));
                (
                    ToolStatus::Failed,
                    [steps, vec![reason]].concat(),
                    None,
                    None,
                )
            }
            Expansion::Prompt {
                prompt,
                mut steps,
                failures,
                exit_code,
            } => {
                steps.push(format!(
                    "expanded to a prompt of {} characters",
                    prompt.chars().count()
                ));
                let status = match failures {
                    0 => ToolStatus::Completed,
                    _ => {
                        self.notice(
                            NoticeLevel::Warning,
                            format!("{name}: {failures} shell command(s) failed; the prompt carries each exit status and stderr"),
                        );
                        ToolStatus::Failed
                    }
                };
                (status, steps, exit_code, Some(prompt))
            }
        };
        self.transcript.update(index, |cell| {
            if let CellKind::Tool(tool) = cell {
                tool.duration = Some(duration);
                tool.status = status;
                tool.exit_code = exit_code.map(i64::from);
                tool.output = output.join("\n");
            }
        });
        if let Some(prompt) = prompt {
            self.send_main(prompt, queue);
        }
    }

    pub(crate) fn custom_help(
        &self,
        items: &mut Vec<PickerItem>,
        entries: &mut Vec<Option<HelpEntry>>,
    ) {
        items.push(PickerItem::header(SECTION));
        entries.push(None);
        self.custom_items(items, entries);
    }

    pub(crate) fn open_custom_commands(&mut self) {
        let mut items = Vec::new();
        let mut entries = Vec::new();
        self.custom_items(&mut items, &mut entries);
        let picker = Picker::new(SECTION, items)
            .filterable()
            .footer("type to filter · enter run or fill in · esc close");
        self.overlay = Some(Overlay::Picker(PickerPurpose::Help(entries), picker));
    }

    fn custom_items(&self, items: &mut Vec<PickerItem>, entries: &mut Vec<Option<HelpEntry>>) {
        let set = match self.custom_commands() {
            Ok(set) => set,
            Err(error) => {
                items.push(
                    PickerItem::choice("unavailable")
                        .detail(error)
                        .badge("error"),
                );
                entries.push(None);
                return;
            }
        };
        let extra = self.host.config.clients.panel_command();
        let (shadowed, runnable): (Vec<_>, Vec<_>) = set
            .commands
            .iter()
            .partition(|entry| crate::commands::is_builtin(&entry.name, extra));
        for entry in &runnable {
            let detail = match &entry.argument_hint {
                Some(hint) => format!("{hint} · {}", about(entry)),
                None => about(entry),
            };
            items.push(
                PickerItem::choice(format!("/{}", entry.name))
                    .detail(detail)
                    .badge(scope(entry)),
            );
            entries.push(Some(HelpEntry::Custom(
                entry.name.clone(),
                entry.takes_arguments(),
            )));
        }
        for entry in shadowed {
            items.push(
                PickerItem::choice(self.shown(&entry.path))
                    .detail(format!(
                        "/{} is shadowed by the built-in /{}; rename the file to run it",
                        entry.name, entry.name
                    ))
                    .badge("warning"),
            );
            entries.push(None);
        }
        for diagnostic in &set.diagnostics {
            let level = match diagnostic.level {
                Level::Info => "info",
                Level::Warning => "warning",
            };
            items.push(
                PickerItem::choice(self.shown(&diagnostic.path))
                    .detail(diagnostic.message.clone())
                    .badge(level),
            );
            entries.push(None);
        }
        if set.commands.is_empty() && set.diagnostics.is_empty() {
            items.push(PickerItem::choice("none yet").detail(ROOTS_HINT));
            entries.push(None);
        }
    }
}

const fn scope(entry: &CommandEntry) -> &'static str {
    match entry.root.scope {
        Scope::User => "user",
        Scope::Project => "project",
    }
}

pub(crate) fn about(entry: &CommandEntry) -> String {
    if let Some(description) = &entry.description {
        return description.clone();
    }
    let relative = entry
        .path
        .strip_prefix(&entry.root.path)
        .unwrap_or(&entry.path);
    format!("{} command {}", scope(entry), relative.display())
}

async fn expand(workspace: PathBuf, parts: Vec<CommandPart>) -> Expansion {
    let paths = parts
        .iter()
        .filter_map(|part| match part {
            CommandPart::File(path) => Some(path.clone()),
            CommandPart::Text(_) | CommandPart::Shell(_) => None,
        })
        .collect::<Vec<_>>();
    let reads = {
        let workspace = workspace.clone();
        nanocode_platform::spawn_blocking(move || read_files(&workspace, paths)).await
    };
    let reads = match reads {
        Ok(reads) => reads,
        Err(error) => return Expansion::Refused(vec![format!("reading @ files failed: {error}")]),
    };
    let mut texts = Vec::with_capacity(reads.len());
    let mut unreadable = Vec::new();
    for (path, read) in reads {
        match read {
            Ok(text) => texts.push((path, text)),
            Err(error) => unreadable.push(format!("@{path} · {error}")),
        }
    }
    if !unreadable.is_empty() {
        return Expansion::Refused(unreadable);
    }
    let mut texts = texts.into_iter();
    let mut prompt = String::new();
    let mut steps = Vec::new();
    let mut failures = 0;
    let mut exit_code = None;
    for part in parts {
        match part {
            CommandPart::Text(text) => prompt.push_str(&text),
            CommandPart::File(_) => {
                let (path, text) = texts.next().expect("every @ path was read");
                steps.push(format!("@{path} · {} bytes", text.len()));
                prompt.push_str(&text);
            }
            CommandPart::Shell(command) => {
                let ran = run(&workspace, &command).await;
                if ran.failed {
                    failures += 1;
                    exit_code = exit_code.or(ran.exit_code);
                }
                steps.push(ran.step);
                prompt.push_str(&ran.text);
            }
        }
    }
    assert!(texts.next().is_none(), "every @ path read is used");
    Expansion::Prompt {
        prompt: prompt.trim().to_owned(),
        steps,
        failures,
        exit_code,
    }
}

fn read_files(workspace: &Path, paths: Vec<String>) -> Vec<(String, Result<String, String>)> {
    paths
        .into_iter()
        .map(|path| {
            let read = std::fs::read_to_string(workspace.join(&path)).map_err(|error| match error
                .kind()
            {
                std::io::ErrorKind::NotFound => "no such file".to_owned(),
                std::io::ErrorKind::InvalidData => "not UTF-8 text".to_owned(),
                _ => error.to_string(),
            });
            (path, read)
        })
        .collect()
}

async fn run(workspace: &Path, command: &str) -> Ran {
    let ran = nanocode_process::run_bash(
        workspace,
        command,
        SHELL_TIMEOUT,
        SHELL_OUTPUT_BYTES,
        SHELL_OUTPUT_BYTES,
        None,
        None,
    )
    .await;
    let output = match ran {
        Ok(output) => output,
        Err(error) => {
            return Ran {
                text: format!("[`{command}` did not run: {error}]"),
                step: format!("!`{command}` · did not run: {error}"),
                failed: true,
                exit_code: None,
            };
        }
    };
    let mut text = output.stdout.trim_end_matches(['\n', '\r']).to_owned();
    let mut step = format!("!`{command}` · exit {}", output.exit_code);
    let failed = output.exit_code != 0;
    if failed {
        separate(&mut text);
        let stderr = output.stderr.trim_end();
        text.push_str(&match stderr.is_empty() {
            true => format!(
                "[`{command}` exited with status {} and wrote nothing to stderr]",
                output.exit_code
            ),
            false => format!(
                "[`{command}` exited with status {}; stderr:\n{stderr}]",
                output.exit_code
            ),
        });
    }
    if output.truncated {
        separate(&mut text);
        text.push_str(&format!(
            "[output past {SHELL_OUTPUT_BYTES} bytes not shown]"
        ));
        step.push_str(&format!(" · output past {SHELL_OUTPUT_BYTES} bytes cut"));
    }
    Ran {
        text,
        step,
        failed,
        exit_code: failed.then_some(output.exit_code),
    }
}

fn separate(text: &mut String) {
    if !text.is_empty() {
        text.push('\n');
    }
}
