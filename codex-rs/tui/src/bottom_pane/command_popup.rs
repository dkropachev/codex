use std::cmp::Reverse;
use std::collections::HashMap;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::widgets::WidgetRef;

use super::picker_style::selection_style;
use super::popup_consts::MAX_POPUP_ROWS;
use super::scroll_state::ScrollState;
use super::selection_popup_common::ColumnWidthConfig;
use super::selection_popup_common::ColumnWidthMode;
use super::selection_popup_common::GenericDisplayRow;
use super::selection_popup_common::measure_rows_height_with_col_width_mode;
use super::selection_popup_common::render_rows_with_col_width_mode;
use super::slash_commands::BuiltinCommandFlags;
use super::slash_commands::CommandMatch;
use super::slash_commands::ServiceTierCommand;
use super::slash_commands::SlashCommandItem;
use super::slash_commands::commands_for_popup;
use super::slash_commands::match_command_name;
use crate::slash_command::SlashCommand;
use crate::workflow_commands::WorkflowCommand;
use crate::workflow_commands::WorkflowCommandOptionHint;

// Hide alias commands in the default popup list so each unique action appears once.
// `quit` is an alias of `exit`, and `btw` is an alias of `side`, so we skip
// those aliases here.
const ALIAS_COMMANDS: &[(SlashCommand, SlashCommand)] = &[
    (SlashCommand::Quit, SlashCommand::Exit),
    (SlashCommand::Btw, SlashCommand::Side),
];
const COMMAND_COLUMN_WIDTH: ColumnWidthConfig = ColumnWidthConfig::new(
    ColumnWidthMode::AutoAllRows,
    /*name_column_width*/ None,
);

/// A selectable item in the popup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CommandItem {
    Builtin(SlashCommand),
    ServiceTier(ServiceTierCommand),
    Workflow(WorkflowCommand),
    WorkflowOption(WorkflowCommandOptionHint),
}

pub(crate) struct CommandPopup {
    disconnected: bool,
    command_filter: String,
    workflow_argument_filter: String,
    commands: Vec<CommandItem>,
    side_conversation_active: bool,
    state: ScrollState,
    daybreak_command_description: Option<&'static str>,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CommandPopupFlags {
    pub(crate) disconnected: bool,
    pub(crate) collaboration_modes_enabled: bool,
    pub(crate) connectors_enabled: bool,
    pub(crate) plugins_command_enabled: bool,
    pub(crate) token_activity_command_enabled: bool,
    pub(crate) service_tier_commands_enabled: bool,
    pub(crate) workflow_commands_enabled: bool,
    pub(crate) daybreak_command_description: Option<&'static str>,
    pub(crate) goal_command_enabled: bool,
    pub(crate) pets_command_enabled: bool,
    pub(crate) dots_enabled: bool,
    pub(crate) voice_command_enabled: bool,
    pub(crate) worktrees_enabled: bool,
    pub(crate) windows_degraded_sandbox_active: bool,
    pub(crate) side_conversation_active: bool,
}

impl From<CommandPopupFlags> for BuiltinCommandFlags {
    fn from(value: CommandPopupFlags) -> Self {
        Self {
            collaboration_modes_enabled: value.collaboration_modes_enabled,
            connectors_enabled: value.connectors_enabled,
            plugins_command_enabled: value.plugins_command_enabled,
            token_activity_command_enabled: value.token_activity_command_enabled,
            service_tier_commands_enabled: value.service_tier_commands_enabled,
            workflow_commands_enabled: value.workflow_commands_enabled,
            daybreak_command_description: value.daybreak_command_description,
            goal_command_enabled: value.goal_command_enabled,
            pets_command_enabled: value.pets_command_enabled,
            dots_enabled: value.dots_enabled,
            voice_command_enabled: value.voice_command_enabled,
            worktrees_enabled: value.worktrees_enabled,
            allow_elevate_sandbox: value.windows_degraded_sandbox_active,
            side_conversation_active: value.side_conversation_active,
        }
    }
}

impl CommandPopup {
    /// Stable sorting keeps menu order for ties. Filtering still prioritizes exact matches
    /// and available commands.
    pub(super) fn with_frequencies(mut self, mut frequencies: HashMap<String, usize>) -> Self {
        for (alias, primary) in ALIAS_COMMANDS {
            let count = frequencies
                .get(alias.command())
                .copied()
                .unwrap_or_default()
                + frequencies
                    .get(primary.command())
                    .copied()
                    .unwrap_or_default();
            frequencies.insert(alias.command().to_owned(), count);
            frequencies.insert(primary.command().to_owned(), count);
        }
        self.commands.sort_by_key(|item| {
            Reverse(frequencies.get(item.command()).copied().unwrap_or_default())
        });
        self.select_default();
        self
    }

    #[cfg(test)]
    pub(crate) fn new(
        flags: CommandPopupFlags,
        service_tier_commands: Vec<ServiceTierCommand>,
    ) -> Self {
        Self::new_with_workflows(flags, service_tier_commands, Vec::new())
    }

    pub(crate) fn new_with_workflows(
        flags: CommandPopupFlags,
        service_tier_commands: Vec<ServiceTierCommand>,
        workflow_commands: Vec<WorkflowCommand>,
    ) -> Self {
        // Keep built-in availability in sync with the composer.
        let commands = commands_for_popup(
            BuiltinCommandFlags {
                side_conversation_active: false,
                ..flags.into()
            },
            &service_tier_commands,
            &workflow_commands,
        )
        .into_iter()
        .filter_map(|command| match command {
            SlashCommandItem::Builtin(cmd) => (!cmd.command().starts_with("debug")
                && cmd != SlashCommand::Apps)
                .then_some(CommandItem::Builtin(cmd)),
            SlashCommandItem::ServiceTier(command) => Some(CommandItem::ServiceTier(command)),
            SlashCommandItem::Workflow(command) => Some(CommandItem::Workflow(command)),
        })
        .collect();
        let mut popup = Self {
            disconnected: flags.disconnected,
            command_filter: String::new(),
            workflow_argument_filter: String::new(),
            commands,
            side_conversation_active: flags.side_conversation_active,
            state: ScrollState::new(),
            daybreak_command_description: flags.daybreak_command_description,
        };
        popup.select_default();
        popup
    }

    /// Changing availability can reorder or hide rows. Never retarget a pending Enter.
    pub(crate) fn set_disconnected(&mut self, disconnected: bool) {
        let selected = self.current_item();
        self.disconnected = disconnected;
        self.restore_selection(selected);
    }

    pub(super) fn restore_selection(&mut self, selected: Option<CommandItem>) {
        let items = self.filtered_items();
        self.state.reset();
        self.state.selected_idx = items
            .iter()
            .position(|item| Some(item) == selected.as_ref());
        self.state.ensure_visible(items.len(), MAX_POPUP_ROWS);
    }

    /// Only a new filter selects the first match. Redraws must also preserve
    /// an empty selection if the previously highlighted command disappeared.
    pub(crate) fn on_composer_text_change(&mut self, text: String) {
        let first_line = text.lines().next().unwrap_or("");
        let previous_filter = self.command_filter.clone();
        let previous_workflow_argument_filter = self.workflow_argument_filter.clone();

        if let Some(stripped) = first_line.strip_prefix('/') {
            // Extract the *first* token (sequence of non-whitespace
            // characters) after the slash so that `/clear something` still
            // shows the help for `/clear`, while the remainder narrows the
            // workflow option-hint surface.
            let token = stripped.trim_start();
            let cmd_token = token.split_whitespace().next().unwrap_or("");
            let workflow_argument_filter = token.strip_prefix(cmd_token).unwrap_or("").trim_start();

            // Update the filter keeping the original case (commands are all
            // lower-case for now but this may change in the future).
            self.command_filter = cmd_token.to_string();
            self.workflow_argument_filter = workflow_argument_filter.to_string();
        } else {
            // The composer no longer starts with '/'. Reset the filter so the
            // popup shows the *full* command list if it is still displayed
            // for some reason.
            self.command_filter.clear();
            self.workflow_argument_filter.clear();
        }

        if self.command_filter != previous_filter
            || self.workflow_argument_filter != previous_workflow_argument_filter
        {
            self.select_default();
        }
    }

    fn select_default(&mut self) {
        let filtered;
        let first = if self.command_filter.is_empty() {
            self.unfiltered_items().next()
        } else {
            filtered = self.filtered();
            filtered.first().map(|(command, _)| command)
        };
        let selected_idx = match first {
            Some(item)
                if item.requires_explicit_selection()
                    && !self.command_filter.eq_ignore_ascii_case(item.command()) =>
            {
                None
            }
            Some(_) => Some(0),
            None => None,
        };
        self.state.reset();
        self.state.selected_idx = selected_idx;
    }

    /// Determine the preferred height of the popup for a given width.
    /// Accounts for wrapped descriptions so that long tooltips don't overflow.
    pub(crate) fn calculate_required_height(&self, width: u16) -> u16 {
        let rows = self.rows_from_matches(self.filtered());

        measure_rows_height_with_col_width_mode(
            &rows,
            &self.state,
            MAX_POPUP_ROWS,
            width,
            COMMAND_COLUMN_WIDTH,
        )
    }

    fn unfiltered_items(&self) -> impl Iterator<Item = &CommandItem> {
        self.commands.iter().filter(|&command| {
            !matches!(command, CommandItem::Builtin(cmd) if ALIAS_COMMANDS.iter().any(|(alias, _)| alias == cmd))
                && self.unavailable_reason(command).is_none()
        })
    }

    /// Preserve usage order within each match tier and compute highlight indices.
    fn filtered(&self) -> Vec<(CommandItem, Option<Vec<usize>>)> {
        let filter = self.command_filter.as_str();
        if filter.is_empty() {
            return self
                .unfiltered_items()
                .cloned()
                .map(|item| (item, None))
                .collect();
        }

        let filter_lower = filter.to_lowercase();
        let filter_chars = filter.chars().count();
        let mut exact = Vec::new();
        let mut prefix = Vec::new();
        for command in &self.commands {
            let matches = match match_command_name(command.command(), &filter_lower) {
                Some(CommandMatch::Exact) => &mut exact,
                Some(CommandMatch::Prefix) => &mut prefix,
                None => continue,
            };
            matches.push((command.clone(), Some((0..filter_chars).collect())));
        }

        let workflow_filter = self.workflow_argument_filter.trim_start();
        for idx in (0..exact.len()).rev() {
            let CommandItem::Workflow(command) = &exact[idx].0 else {
                continue;
            };
            if !command.command.eq_ignore_ascii_case(filter) {
                continue;
            }
            let option_rows = workflow_value_hint_rows(command, workflow_filter)
                .unwrap_or_else(|| {
                    let current_token = current_workflow_argument_token(workflow_filter);
                    let option_hint_filter = if current_token.starts_with('-') {
                        current_token
                    } else if workflow_filter
                        .chars()
                        .last()
                        .is_some_and(char::is_whitespace)
                    {
                        workflow_filter
                            .split_whitespace()
                            .last()
                            .filter(|token| token.starts_with("--"))
                            .unwrap_or("")
                    } else {
                        workflow_filter.trim()
                    };
                    command
                        .option_hints
                        .iter()
                        .filter(|option| option.display.starts_with(option_hint_filter))
                        .cloned()
                        .collect()
                })
                .into_iter()
                .map(CommandItem::WorkflowOption)
                .map(|option| (option, None))
                .collect::<Vec<_>>();
            exact.splice(idx + 1..idx + 1, option_rows);
        }

        exact.extend(prefix);
        if self.side_conversation_active || self.disconnected {
            exact.sort_by_key(|(item, _)| self.unavailable_reason(item).is_some());
        }
        exact
    }

    pub(crate) fn filtered_items(&self) -> Vec<CommandItem> {
        self.filtered().into_iter().map(|(c, _)| c).collect()
    }

    /// With no actionable selection, don't reinterpret a disabled offline row
    /// or a lost highlight as a request to submit the underlying draft.
    pub(crate) fn blocks_submit_fallback(&self) -> bool {
        (self.disconnected || self.state.selected_idx.is_none())
            && !self.filtered_items().is_empty()
    }

    fn rows_from_matches(
        &self,
        matches: Vec<(CommandItem, Option<Vec<usize>>)>,
    ) -> Vec<GenericDisplayRow> {
        matches
            .into_iter()
            .enumerate()
            .map(|(index, (item, indices))| {
                let name = format!("/{}", item.command());
                let description = if matches!(item, CommandItem::Builtin(SlashCommand::Daybreak)) {
                    self.daybreak_command_description
                        .map(ToString::to_string)
                        .or_else(|| item.description().map(ToString::to_string))
                } else {
                    item.description().map(ToString::to_string)
                };
                let (name, name_prefix_spans, is_disabled) = match &item {
                    CommandItem::WorkflowOption(option) => {
                        (option.display.clone(), vec!["  ".into()], true)
                    }
                    _ => (name, Vec::new(), false),
                };
                let disabled_reason = self.unavailable_reason(&item);
                let unavailable = disabled_reason.is_some();
                let mut selection_prefix =
                    vec![if self.state.selected_idx == Some(index) && !unavailable {
                        "› ".into()
                    } else {
                        "  ".into()
                    }];
                selection_prefix.extend(name_prefix_spans);
                GenericDisplayRow {
                    category_tag: None,
                    name,
                    name_prefix_spans: selection_prefix,
                    selection_style: Some(selection_style()),
                    match_indices: indices.map(|v| v.into_iter().map(|i| i + 1).collect()),
                    display_shortcut: None,
                    description,
                    wrap_indent: None,
                    is_disabled: is_disabled || unavailable,
                    disabled_reason: disabled_reason.map(str::to_owned),
                    ..Default::default()
                }
            })
            .collect()
    }

    /// Move the selection cursor one step up.
    pub(crate) fn move_up(&mut self) {
        let len = self.filtered_items().len();
        for _ in 0..len {
            self.state.move_up_wrap(len);
            if self.selected_item().is_some() {
                break;
            }
        }
        self.state.ensure_visible(len, MAX_POPUP_ROWS.min(len));
    }

    /// Move the selection cursor one step down.
    pub(crate) fn move_down(&mut self) {
        let matches_len = self.filtered_items().len();
        for _ in 0..matches_len {
            self.state.move_down_wrap(matches_len);
            if self.selected_item().is_some() {
                break;
            }
        }
        self.state
            .ensure_visible(matches_len, MAX_POPUP_ROWS.min(matches_len));
    }

    /// Remember the row even if it is temporarily disabled.
    pub(super) fn current_item(&self) -> Option<CommandItem> {
        self.state
            .selected_idx
            .and_then(|idx| self.filtered_items().into_iter().nth(idx))
    }

    pub(crate) fn selected_item(&self) -> Option<CommandItem> {
        self.current_item().filter(|item| {
            !matches!(item, CommandItem::WorkflowOption(_))
                && self.unavailable_reason(item).is_none()
        })
    }

    /// Find an unhighlighted shutdown command eligible for text completion only.
    pub(super) fn unselected_tab_completion(&self, items: &[CommandItem]) -> Option<CommandItem> {
        let [item] = items else {
            return None;
        };
        (self.state.selected_idx.is_none()
            && !self.command_filter.is_empty()
            && item.requires_explicit_selection()
            && self.unavailable_reason(item).is_none())
        .then(|| item.clone())
    }

    fn unavailable_reason(&self, item: &CommandItem) -> Option<&'static str> {
        if self.disconnected
            && !matches!(item, CommandItem::Builtin(cmd) if cmd.available_when_disconnected())
        {
            return Some("requires a server connection");
        }
        if self.side_conversation_active
            && !matches!(item, CommandItem::Builtin(cmd) if cmd.available_in_side_conversation())
        {
            return Some("not available in a side conversation");
        }
        None
    }

    pub(crate) fn unique_workflow_option_name_completion(&self) -> Option<String> {
        let current_token = current_workflow_argument_token(&self.workflow_argument_filter);
        if current_token.is_empty() || !current_token.starts_with('-') {
            return None;
        }

        let mut candidates = self
            .commands
            .iter()
            .filter_map(|command| match command {
                CommandItem::Workflow(command)
                    if command.command.eq_ignore_ascii_case(&self.command_filter) =>
                {
                    Some(command)
                }
                _ => None,
            })
            .flat_map(|command| command.option_hints.iter())
            .filter(|option| !option.display.chars().any(char::is_whitespace))
            .filter(|option| option.display.starts_with(current_token))
            .map(|option| option.display.clone())
            .collect::<Vec<_>>();
        candidates.sort_unstable();
        candidates.dedup();

        let [candidate] = candidates.as_slice() else {
            return None;
        };
        Some(candidate.clone())
    }

    pub(crate) fn unique_workflow_option_value_completion(&self) -> Option<String> {
        let mut candidates = self
            .commands
            .iter()
            .filter_map(|command| match command {
                CommandItem::Workflow(command)
                    if command.command.eq_ignore_ascii_case(&self.command_filter) =>
                {
                    Some(command)
                }
                _ => None,
            })
            .flat_map(|command| {
                workflow_value_candidates(command, self.workflow_argument_filter.trim_start())
            })
            .collect::<Vec<_>>();
        candidates.sort_unstable();
        candidates.dedup();

        let [candidate] = candidates.as_slice() else {
            return None;
        };
        Some(candidate.clone())
    }
}

fn workflow_value_hint_rows(
    command: &WorkflowCommand,
    workflow_filter: &str,
) -> Option<Vec<WorkflowCommandOptionHint>> {
    let (option_name, value_prefix) = workflow_value_context(workflow_filter)?;
    Some(
        command
            .option_hints
            .iter()
            .filter_map(|option| {
                let (raw, insertion) = option_value_parts(&option.display)?;
                (option_name_from_display(&option.display) == Some(option_name)
                    && raw.starts_with(value_prefix))
                .then(|| WorkflowCommandOptionHint {
                    display: format!("{option_name} {insertion}"),
                    description: option.description.clone(),
                })
            })
            .collect(),
    )
}

fn workflow_value_candidates(command: &WorkflowCommand, workflow_filter: &str) -> Vec<String> {
    let Some((option_name, value_prefix)) = workflow_value_context(workflow_filter) else {
        return Vec::new();
    };
    command
        .option_hints
        .iter()
        .filter_map(|option| {
            let (raw, insertion) = option_value_parts(&option.display)?;
            (option_name_from_display(&option.display) == Some(option_name)
                && raw.starts_with(value_prefix))
            .then(|| insertion.to_string())
        })
        .collect()
}

fn workflow_value_context(workflow_filter: &str) -> Option<(&str, &str)> {
    let tokens = workflow_filter.split_whitespace().collect::<Vec<_>>();
    if let Some((option_name, value_prefix)) = tokens.last().and_then(|token| token.split_once('='))
        && option_name.starts_with("--")
    {
        return Some((option_name, value_prefix));
    }
    if tokens.len() < 2
        || workflow_filter
            .chars()
            .last()
            .is_some_and(char::is_whitespace)
    {
        return None;
    }
    let value_prefix = tokens.last()?;
    let option_name = tokens.get(tokens.len().checked_sub(2)?)?;
    option_name
        .starts_with("--")
        .then_some((*option_name, *value_prefix))
}

fn current_workflow_argument_token(workflow_filter: &str) -> &str {
    workflow_filter
        .rsplit(char::is_whitespace)
        .next()
        .unwrap_or("")
        .trim()
}

fn option_name_from_display(display: &str) -> Option<&str> {
    display.split_whitespace().next()
}

fn option_value_parts(display: &str) -> Option<(String, &str)> {
    let (_, insertion) = display.split_once(char::is_whitespace)?;
    let insertion = insertion.trim();
    let arguments = shlex::split(insertion)?;
    let [argument] = arguments.as_slice() else {
        return None;
    };
    let raw = match serde_json::from_str::<serde_json::Value>(argument) {
        Ok(serde_json::Value::String(value)) => value,
        Ok(_) | Err(_) => argument.clone(),
    };
    Some((raw, insertion))
}

impl CommandItem {
    pub(super) fn requires_explicit_selection(&self) -> bool {
        matches!(
            self,
            Self::Builtin(SlashCommand::Exit | SlashCommand::Quit | SlashCommand::Logout)
        )
    }

    pub(crate) fn command(&self) -> &str {
        match self {
            Self::Builtin(cmd) => cmd.command(),
            Self::ServiceTier(command) => &command.name,
            Self::Workflow(command) => &command.command,
            Self::WorkflowOption(option) => &option.display,
        }
    }

    fn description(&self) -> Option<&str> {
        match self {
            Self::Builtin(cmd) => Some(cmd.description()),
            Self::ServiceTier(command) => Some(&command.description),
            Self::Workflow(command) => Some(&command.description),
            Self::WorkflowOption(option) => option.description.as_deref(),
        }
    }
}

impl WidgetRef for CommandPopup {
    fn render_ref(&self, area: Rect, buf: &mut Buffer) {
        let rows = self.rows_from_matches(self.filtered());
        render_rows_with_col_width_mode(
            area,
            buf,
            &rows,
            &self.state,
            MAX_POPUP_ROWS,
            "no matches",
            COMMAND_COLUMN_WIDTH,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    use std::path::PathBuf;

    #[test]
    fn unavailable_side_conversation_command_is_shown_only_when_searched() {
        let mut popup = CommandPopup::new(
            CommandPopupFlags {
                side_conversation_active: true,
                ..CommandPopupFlags::default()
            },
            Vec::new(),
        );
        popup.on_composer_text_change("/".to_string());
        assert!(
            !popup
                .filtered_items()
                .contains(&CommandItem::Builtin(SlashCommand::Resume))
        );

        popup.on_composer_text_change("/resu".to_string());
        assert_eq!(
            popup.filtered_items(),
            vec![CommandItem::Builtin(SlashCommand::Resume)]
        );
        assert_eq!(popup.selected_item(), None);

        let width = 76;
        let area = Rect::new(
            /*x*/ 0,
            /*y*/ 0,
            width,
            popup.calculate_required_height(width),
        );
        let mut buf = Buffer::empty(area);
        popup.render_ref(area, &mut buf);
        insta::assert_snapshot!("side_conversation_unavailable_command", format!("{buf:?}"));
        popup.on_composer_text_change("/a".to_string());
        popup.move_up();
        assert!(popup.selected_item().is_some());
    }

    #[test]
    fn filter_includes_init_when_typing_prefix() {
        let mut popup = CommandPopup::new(CommandPopupFlags::default(), Vec::new());
        // Simulate the composer line starting with '/in' so the popup filters
        // matching commands by prefix.
        popup.on_composer_text_change("/in".to_string());

        // Access the filtered list via the selected command and ensure that
        // one of the matches is the new "init" command.
        let matches = popup.filtered_items();
        let has_init = matches.iter().any(|item| match item {
            CommandItem::Builtin(cmd) => cmd.command() == "init",
            CommandItem::ServiceTier(_) => false,
            CommandItem::Workflow(_) => false,
            CommandItem::WorkflowOption(_) => false,
        });
        assert!(
            has_init,
            "expected '/init' to appear among filtered commands"
        );
    }

    #[test]
    fn selecting_init_by_exact_match() {
        let mut popup = CommandPopup::new(CommandPopupFlags::default(), Vec::new());
        popup.on_composer_text_change("/init".to_string());

        // When an exact match exists, the selected command should be that
        // command by default.
        let selected = popup.selected_item();
        match selected {
            Some(CommandItem::Builtin(cmd)) => assert_eq!(cmd.command(), "init"),
            Some(CommandItem::ServiceTier(command)) => {
                panic!("expected init command, got service tier {command:?}")
            }
            Some(CommandItem::Workflow(command)) => {
                panic!("expected init command, got workflow {command:?}")
            }
            Some(CommandItem::WorkflowOption(option)) => {
                panic!("expected init command, got workflow option {option:?}")
            }
            None => panic!("expected a selected command for exact match"),
        }
    }

    #[test]
    fn model_is_first_suggestion_for_mo() {
        let mut popup = CommandPopup::new(CommandPopupFlags::default(), Vec::new());
        popup.on_composer_text_change("/mo".to_string());
        let matches = popup.filtered_items();
        match matches.first() {
            Some(CommandItem::Builtin(cmd)) => assert_eq!(cmd.command(), "model"),
            Some(CommandItem::ServiceTier(command)) => {
                panic!("expected model command, got service tier {command:?}")
            }
            Some(CommandItem::Workflow(command)) => {
                panic!("expected model command, got workflow {command:?}")
            }
            Some(CommandItem::WorkflowOption(option)) => {
                panic!("expected model command, got workflow option {option:?}")
            }
            None => panic!("expected at least one match for '/mo'"),
        }
    }

    #[test]
    fn service_tier_command_uses_catalog_name_and_description() {
        let mut popup = CommandPopup::new(
            CommandPopupFlags {
                service_tier_commands_enabled: true,
                ..CommandPopupFlags::default()
            },
            vec![ServiceTierCommand {
                id: "priority".to_string(),
                name: "fast".to_string(),
                description: "Fastest inference with increased plan usage".to_string(),
            }],
        );
        popup.on_composer_text_change("/fa".to_string());

        match popup.selected_item() {
            Some(CommandItem::ServiceTier(command)) => assert_eq!(
                command,
                ServiceTierCommand {
                    id: "priority".to_string(),
                    name: "fast".to_string(),
                    description: "Fastest inference with increased plan usage".to_string(),
                }
            ),
            other => panic!("expected fast service tier to be selected, got {other:?}"),
        }
        let rows = popup.rows_from_matches(popup.filtered());
        assert_eq!(
            rows.first().and_then(|row| row.description.as_deref()),
            Some("Fastest inference with increased plan usage")
        );
    }

    #[test]
    fn workflow_command_uses_manifest_name_and_description() {
        let workflow = WorkflowCommand {
            id: "code-review".to_string(),
            command: "code-review".to_string(),
            description: "Run a code review workflow.".to_string(),
            option_hints: Vec::new(),
            workflow_dir: PathBuf::from("/tmp/code-review"),
        };
        let mut popup = CommandPopup::new_with_workflows(
            CommandPopupFlags {
                workflow_commands_enabled: true,
                ..CommandPopupFlags::default()
            },
            Vec::new(),
            vec![workflow.clone()],
        );
        popup.on_composer_text_change("/code".to_string());

        assert_eq!(popup.selected_item(), Some(CommandItem::Workflow(workflow)));
        let rows = popup.rows_from_matches(popup.filtered());
        assert_eq!(
            rows.first().and_then(|row| row.description.as_deref()),
            Some("Run a code review workflow.")
        );

        let width = 72;
        let area = Rect::new(
            /*x*/ 0,
            /*y*/ 0,
            width,
            popup.calculate_required_height(width),
        );
        let mut buf = Buffer::empty(area);
        popup.render_ref(area, &mut buf);
        insta::assert_snapshot!("command_popup_workflow", format!("{buf:?}"));
    }

    #[test]
    fn workflow_exact_command_shows_schema_field_hints() {
        let workflow = WorkflowCommand {
            id: "code-review".to_string(),
            command: "code-review".to_string(),
            description: "Run a code review workflow.".to_string(),
            option_hints: vec![
                WorkflowCommandOptionHint {
                    display: "--action".to_string(),
                    description: Some("Run mode.".to_string()),
                },
                WorkflowCommandOptionHint {
                    display: "--include-preexisting".to_string(),
                    description: Some("Keep preexisting findings.".to_string()),
                },
            ],
            workflow_dir: PathBuf::from("/tmp/code-review"),
        };
        let mut popup = CommandPopup::new_with_workflows(
            CommandPopupFlags {
                workflow_commands_enabled: true,
                ..CommandPopupFlags::default()
            },
            Vec::new(),
            vec![workflow],
        );
        popup.on_composer_text_change("/code-review --a".to_string());

        let rows = popup.rows_from_matches(popup.filtered());
        assert_eq!(
            rows.into_iter()
                .map(|row| (row.name, row.description, row.is_disabled))
                .collect::<Vec<_>>(),
            vec![
                (
                    "/code-review".to_string(),
                    Some("Run a code review workflow.".to_string()),
                    false,
                ),
                ("--action".to_string(), Some("Run mode.".to_string()), true,),
            ]
        );
    }

    #[test]
    fn workflow_schema_and_dynamic_field_completion_snapshot() {
        let mut popup = workflow_completion_popup(vec![
            WorkflowCommandOptionHint {
                display: "--action".to_string(),
                description: Some("Run mode from inputSchema.".to_string()),
            },
            WorkflowCommandOptionHint {
                display: "--report".to_string(),
                description: Some("Report supplied by complete().".to_string()),
            },
        ]);
        popup.on_composer_text_change("/code-review --".to_string());

        insta::assert_snapshot!(
            "command_popup_workflow_schema_and_dynamic_fields",
            render_popup(&popup)
        );
    }

    #[test]
    fn workflow_schema_enum_value_completion_snapshot() {
        let mut popup = workflow_completion_popup(vec![
            WorkflowCommandOptionHint {
                display: "--action review".to_string(),
                description: Some("Run mode.".to_string()),
            },
            WorkflowCommandOptionHint {
                display: "--action list-reports".to_string(),
                description: Some("Run mode.".to_string()),
            },
        ]);
        popup.on_composer_text_change("/code-review --action li".to_string());

        insta::assert_snapshot!(
            "command_popup_workflow_schema_enum_value",
            render_popup(&popup)
        );
    }

    #[test]
    fn workflow_completion_failure_snapshot() {
        let mut popup = workflow_completion_popup(Vec::new());
        popup.on_composer_text_change("/code-review --action".to_string());

        insta::assert_snapshot!(
            "command_popup_workflow_completion_failure",
            render_popup(&popup)
        );
    }

    fn workflow_completion_popup(option_hints: Vec<WorkflowCommandOptionHint>) -> CommandPopup {
        CommandPopup::new_with_workflows(
            CommandPopupFlags {
                workflow_commands_enabled: true,
                ..CommandPopupFlags::default()
            },
            Vec::new(),
            vec![WorkflowCommand {
                id: "code-review".to_string(),
                command: "code-review".to_string(),
                description: "Run a code review workflow.".to_string(),
                option_hints,
                workflow_dir: PathBuf::from("/tmp/code-review"),
            }],
        )
    }

    fn render_popup(popup: &CommandPopup) -> String {
        let width = 72;
        let area = Rect::new(
            /*x*/ 0,
            /*y*/ 0,
            width,
            popup.calculate_required_height(width),
        );
        let mut buf = Buffer::empty(area);
        popup.render_ref(area, &mut buf);
        format!("{buf:?}")
    }

    #[test]
    fn workflow_unique_option_completion_returns_flag_name_only() {
        let workflow = WorkflowCommand {
            id: "code-review".to_string(),
            command: "code-review".to_string(),
            description: "Run a code review workflow.".to_string(),
            option_hints: vec![
                WorkflowCommandOptionHint {
                    display: "--action".to_string(),
                    description: Some("Run mode.".to_string()),
                },
                WorkflowCommandOptionHint {
                    display: "--allowed-areas".to_string(),
                    description: Some("Allowed areas.".to_string()),
                },
            ],
            workflow_dir: PathBuf::from("/tmp/code-review"),
        };
        let mut popup = CommandPopup::new_with_workflows(
            CommandPopupFlags {
                workflow_commands_enabled: true,
                ..CommandPopupFlags::default()
            },
            Vec::new(),
            vec![workflow],
        );

        popup.on_composer_text_change("/code-review --acti".to_string());
        assert_eq!(
            popup.unique_workflow_option_name_completion(),
            Some("--action".to_string())
        );

        popup.on_composer_text_change("/code-review --a".to_string());
        assert_eq!(popup.unique_workflow_option_name_completion(), None);

        popup.on_composer_text_change("/code-review --action list-reports --allo".to_string());
        assert_eq!(
            popup.unique_workflow_option_name_completion(),
            Some("--allowed-areas".to_string())
        );
    }

    #[test]
    fn workflow_option_hint_rows_use_current_argument_token_after_existing_args() {
        let workflow = WorkflowCommand {
            id: "code-review".to_string(),
            command: "code-review".to_string(),
            description: "Run a code review workflow.".to_string(),
            option_hints: vec![
                WorkflowCommandOptionHint {
                    display: "--action".to_string(),
                    description: Some("Run mode.".to_string()),
                },
                WorkflowCommandOptionHint {
                    display: "--allowed-areas".to_string(),
                    description: Some("Allowed areas.".to_string()),
                },
            ],
            workflow_dir: PathBuf::from("/tmp/code-review"),
        };
        let mut popup = CommandPopup::new_with_workflows(
            CommandPopupFlags {
                workflow_commands_enabled: true,
                ..CommandPopupFlags::default()
            },
            Vec::new(),
            vec![workflow],
        );
        popup.on_composer_text_change("/code-review --action list-reports --allo".to_string());

        let rows = popup.rows_from_matches(popup.filtered());
        assert_eq!(
            rows.into_iter().map(|row| row.name).collect::<Vec<_>>(),
            vec!["/code-review".to_string(), "--allowed-areas".to_string(),]
        );
    }

    #[test]
    fn workflow_option_value_completion_uses_value_hint_enums() {
        let workflow = WorkflowCommand {
            id: "code-review".to_string(),
            command: "code-review".to_string(),
            description: "Run a code review workflow.".to_string(),
            option_hints: vec![
                WorkflowCommandOptionHint {
                    display: "--action list-reports".to_string(),
                    description: Some("Run mode.".to_string()),
                },
                WorkflowCommandOptionHint {
                    display: "--allowed-areas Test".to_string(),
                    description: Some("Allowed areas.".to_string()),
                },
            ],
            workflow_dir: PathBuf::from("/tmp/code-review"),
        };
        let mut popup = CommandPopup::new_with_workflows(
            CommandPopupFlags {
                workflow_commands_enabled: true,
                ..CommandPopupFlags::default()
            },
            Vec::new(),
            vec![workflow],
        );
        popup.on_composer_text_change("/code-review --action li".to_string());

        assert_eq!(
            popup.unique_workflow_option_value_completion(),
            Some("list-reports".to_string())
        );
        let rows = popup.rows_from_matches(popup.filtered());
        assert_eq!(
            rows.into_iter().map(|row| row.name).collect::<Vec<_>>(),
            vec![
                "/code-review".to_string(),
                "--action list-reports".to_string(),
            ]
        );

        popup.on_composer_text_change(
            "/code-review --action list-reports --allowed-areas T".to_string(),
        );

        assert_eq!(
            popup.unique_workflow_option_value_completion(),
            Some("Test".to_string())
        );
        let rows = popup.rows_from_matches(popup.filtered());
        assert_eq!(
            rows.into_iter().map(|row| row.name).collect::<Vec<_>>(),
            vec![
                "/code-review".to_string(),
                "--allowed-areas Test".to_string(),
            ]
        );
    }

    #[test]
    fn workflow_command_hidden_when_disabled() {
        let mut popup = CommandPopup::new_with_workflows(
            CommandPopupFlags::default(),
            Vec::new(),
            vec![WorkflowCommand {
                id: "code-review".to_string(),
                command: "code-review".to_string(),
                description: "Run a code review workflow.".to_string(),
                option_hints: Vec::new(),
                workflow_dir: PathBuf::from("/tmp/code-review"),
            }],
        );
        popup.on_composer_text_change("/code".to_string());

        assert_eq!(popup.filtered_items(), Vec::new());
    }

    #[test]
    fn command_popup_wrap_boundary_preserves_following_choice() {
        let mut popup = CommandPopup::new(
            CommandPopupFlags {
                service_tier_commands_enabled: true,
                ..CommandPopupFlags::default()
            },
            vec![
                ServiceTierCommand {
                    id: "priority".to_string(),
                    name: "tier-one".to_string(),
                    description: "Use faster inference".to_string(),
                },
                ServiceTierCommand {
                    id: "default".to_string(),
                    name: "tier-two".to_string(),
                    description: "Keep default speed".to_string(),
                },
            ],
        );
        popup.on_composer_text_change("/tier".to_string());

        // The first description exactly fits at width 33, including the left inset.
        // Rendering at the requested height must also retain the second choice
        // when the first description wraps one column below that boundary.
        let mut snapshots = Vec::new();
        for width in [32, 33, 34] {
            let area = Rect::new(
                /*x*/ 0,
                /*y*/ 0,
                width,
                popup.calculate_required_height(width),
            );
            let mut buf = Buffer::empty(area);
            popup.render_ref(area, &mut buf);

            let snapshot = format!("{buf:?}");
            assert!(snapshot.contains("/tier-two"));
            assert!(snapshot.contains("Keep default speed"));
            snapshots.push(format!("width {width}\n{snapshot}"));
        }

        insta::assert_snapshot!("command_popup_wrap_boundary", snapshots.join("\n\n"));
    }

    #[test]
    fn filtered_commands_keep_presentation_order_for_prefix() {
        let mut popup = CommandPopup::new(CommandPopupFlags::default(), Vec::new());
        popup.on_composer_text_change("/m".to_string());

        let cmds: Vec<String> = popup
            .filtered_items()
            .into_iter()
            .map(|item| item.command().to_string())
            .collect();
        assert_eq!(
            cmds,
            vec![
                "model".to_string(),
                "memories".to_string(),
                "mention".to_string(),
                "mcp".to_string()
            ]
        );
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    fn app_command_popup_snapshot() {
        let mut popup = CommandPopup::new(CommandPopupFlags::default(), Vec::new());
        popup.on_composer_text_change("/app".to_string());

        let width = 72;
        let area = Rect::new(
            /*x*/ 0,
            /*y*/ 0,
            width,
            popup.calculate_required_height(width),
        );
        let mut buf = Buffer::empty(area);
        popup.render_ref(area, &mut buf);

        insta::assert_snapshot!("command_popup_app", format!("{buf:?}"));
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    fn voice_command_popup_snapshot() {
        let mut popup = CommandPopup::new(
            CommandPopupFlags {
                voice_command_enabled: true,
                ..CommandPopupFlags::default()
            },
            Vec::new(),
        );
        popup.on_composer_text_change("/voice".to_string());

        let width = 72;
        let area = Rect::new(
            /*x*/ 0,
            /*y*/ 0,
            width,
            popup.calculate_required_height(width),
        );
        let mut buf = Buffer::empty(area);
        popup.render_ref(area, &mut buf);

        insta::assert_snapshot!("command_popup_voice", format!("{buf:?}"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn default_command_popup_items_snapshot() {
        let mut popup = CommandPopup::new(CommandPopupFlags::default(), Vec::new());
        popup.on_composer_text_change("/".to_string());

        let commands = popup
            .filtered_items()
            .into_iter()
            .map(|item| {
                let command = item.command();
                let description = item.description().unwrap_or_default();
                format!("/{command} - {description}")
            })
            .collect::<Vec<_>>()
            .join("\n");

        insta::assert_snapshot!("command_popup_default_items", commands);
    }

    #[test]
    fn prefix_filter_limits_matches_for_ac() {
        let mut popup = CommandPopup::new(CommandPopupFlags::default(), Vec::new());
        popup.on_composer_text_change("/ac".to_string());

        let cmds: Vec<String> = popup
            .filtered_items()
            .into_iter()
            .map(|item| item.command().to_string())
            .collect();
        assert!(
            !cmds.iter().any(|cmd| cmd == "compact"),
            "expected prefix search for '/ac' to exclude 'compact', got {cmds:?}"
        );
    }

    #[test]
    fn changing_filter_resets_selection_after_scrolling() {
        let mut popup = CommandPopup::new(CommandPopupFlags::default(), Vec::new());
        popup.on_composer_text_change("/".to_string());

        for _ in 0..MAX_POPUP_ROWS {
            popup.move_down();
        }
        assert!(popup.state.scroll_top > 0);

        popup.on_composer_text_change("/st".to_string());

        assert_eq!(
            popup.selected_item(),
            Some(CommandItem::Builtin(SlashCommand::Status))
        );
        assert_eq!(popup.state.scroll_top, 0);
        let width = 72;
        let area = Rect::new(
            /*x*/ 0,
            /*y*/ 0,
            width,
            popup.calculate_required_height(width),
        );
        let mut buf = Buffer::empty(area);
        popup.render_ref(area, &mut buf);
        insta::assert_snapshot!(
            "command_popup_filter_reset_after_scroll",
            format!("{buf:?}")
        );
    }

    #[test]
    fn ranked_shutdown_commands_require_explicit_selection() {
        let mut popup = CommandPopup::new(CommandPopupFlags::default(), Vec::new())
            .with_frequencies(HashMap::from([("quit".into(), 2), ("btw".into(), 1)]));
        popup.on_composer_text_change("/".into());
        assert_eq!(popup.selected_item(), None);
        assert!(popup.blocks_submit_fallback());
        let rows = popup.rows_from_matches(popup.filtered());
        let labels = rows
            .iter()
            .take(3)
            .map(|row| format!("{}{}", row.name_prefix_spans[0].content, row.name))
            .collect::<Vec<_>>();
        insta::assert_snapshot!(format!("{labels:?}"), @r#"["  /exit", "  /side", "  /model"]"#);
        popup.move_down();
        assert_eq!(
            popup.selected_item(),
            Some(CommandItem::Builtin(SlashCommand::Exit))
        );
        popup.on_composer_text_change("/".into());
        let rows = popup.rows_from_matches(popup.filtered());
        let label = format!("{}{}", rows[0].name_prefix_spans[0].content, rows[0].name);
        insta::assert_snapshot!(label, @"› /exit");
        assert_eq!(
            popup.selected_item(),
            Some(CommandItem::Builtin(SlashCommand::Exit))
        );
        popup.on_composer_text_change("/logo".into());
        assert_eq!(popup.selected_item(), None);
        popup.on_composer_text_change("/logout".into());
        assert_eq!(
            popup.selected_item(),
            Some(CommandItem::Builtin(SlashCommand::Logout))
        );
    }

    #[test]
    fn quit_hidden_in_empty_filter_but_shown_for_prefix() {
        let mut popup = CommandPopup::new(CommandPopupFlags::default(), Vec::new());
        popup.on_composer_text_change("/".to_string());
        let items = popup.filtered_items();
        assert!(!items.contains(&CommandItem::Builtin(SlashCommand::Quit)));

        popup.on_composer_text_change("/qu".to_string());
        let items = popup.filtered_items();
        assert!(items.contains(&CommandItem::Builtin(SlashCommand::Quit)));
    }

    #[test]
    fn btw_hidden_in_empty_filter_but_shown_for_prefix() {
        let mut popup = CommandPopup::new(CommandPopupFlags::default(), Vec::new());
        popup.on_composer_text_change("/".to_string());
        let items = popup.filtered_items();
        assert!(!items.contains(&CommandItem::Builtin(SlashCommand::Btw)));

        popup.on_composer_text_change("/bt".to_string());
        let items = popup.filtered_items();
        assert!(items.contains(&CommandItem::Builtin(SlashCommand::Btw)));
    }

    #[test]
    fn config_planner_and_preferences_commands_have_distinct_popup_entries() {
        let mut popup = CommandPopup::new(
            CommandPopupFlags {
                collaboration_modes_enabled: true,
                ..CommandPopupFlags::default()
            },
            Vec::new(),
        );
        let mut snapshots = Vec::new();
        for (input, command) in [
            ("/config", SlashCommand::Config),
            ("/preferences", SlashCommand::Preferences),
        ] {
            popup.on_composer_text_change(input.to_string());
            assert_eq!(popup.selected_item(), Some(CommandItem::Builtin(command)));
            let width = 76;
            let area = Rect::new(
                /*x*/ 0,
                /*y*/ 0,
                width,
                popup.calculate_required_height(width),
            );
            let mut buf = Buffer::empty(area);
            popup.render_ref(area, &mut buf);
            snapshots.push(format!("{input}\n{buf:?}"));
        }
        insta::assert_snapshot!(
            "command_popup_config_and_preferences",
            snapshots.join("\n\n")
        );
    }

    #[test]
    fn preferences_command_remains_visible_without_collaboration_modes() {
        let mut popup = CommandPopup::new(CommandPopupFlags::default(), Vec::new());
        popup.on_composer_text_change("/preferences".to_string());
        assert_eq!(
            popup.selected_item(),
            Some(CommandItem::Builtin(SlashCommand::Preferences))
        );
        popup.on_composer_text_change("/config".to_string());
        assert_eq!(popup.selected_item(), None);
    }

    #[test]
    fn plan_command_hidden_when_collaboration_modes_disabled() {
        let mut popup = CommandPopup::new(CommandPopupFlags::default(), Vec::new());
        popup.on_composer_text_change("/".to_string());

        let cmds: Vec<String> = popup
            .filtered_items()
            .into_iter()
            .map(|item| item.command().to_string())
            .collect();
        assert!(
            !cmds.iter().any(|cmd| cmd == "plan"),
            "expected '/plan' to be hidden when collaboration modes are disabled, got {cmds:?}"
        );
    }

    #[test]
    fn plan_command_visible_when_collaboration_modes_enabled() {
        let mut popup = CommandPopup::new(
            CommandPopupFlags {
                disconnected: false,
                collaboration_modes_enabled: true,
                connectors_enabled: false,
                plugins_command_enabled: false,
                token_activity_command_enabled: false,
                service_tier_commands_enabled: false,
                workflow_commands_enabled: false,
                daybreak_command_description: None,
                goal_command_enabled: false,
                pets_command_enabled: false,
                dots_enabled: false,
                voice_command_enabled: false,
                worktrees_enabled: true,
                windows_degraded_sandbox_active: false,
                side_conversation_active: false,
            },
            Vec::new(),
        );
        popup.on_composer_text_change("/plan".to_string());

        match popup.selected_item() {
            Some(CommandItem::Builtin(cmd)) => assert_eq!(cmd.command(), "plan"),
            Some(CommandItem::ServiceTier(command)) => {
                panic!("expected plan command, got service tier {command:?}")
            }
            Some(CommandItem::Workflow(command)) => {
                panic!("expected plan command, got workflow {command:?}")
            }
            Some(CommandItem::WorkflowOption(option)) => {
                panic!("expected plan command, got workflow option {option:?}")
            }
            other => panic!("expected plan to be selected for exact match, got {other:?}"),
        }
    }

    #[test]
    fn debug_commands_are_hidden_from_popup() {
        let popup = CommandPopup::new(CommandPopupFlags::default(), Vec::new());
        let cmds: Vec<String> = popup
            .filtered_items()
            .into_iter()
            .map(|item| item.command().to_string())
            .collect();

        assert!(
            !cmds.iter().any(|name| name.starts_with("debug")),
            "expected no /debug* command in popup menu, got {cmds:?}"
        );
    }
}
