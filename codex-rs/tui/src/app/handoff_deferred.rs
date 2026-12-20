//! App-level actions that would discard a deferred handoff when changing threads.

use super::*;

type DeferredAppAction = Box<dyn Fn() -> AppEvent + Send + Sync>;

impl App {
    pub(super) fn confirm_deferred_discard_app_event(&mut self, event: &AppEvent) -> bool {
        if !self.chat_widget.has_pending_deferred_handoff() {
            return false;
        }
        let action: Option<(&str, DeferredAppAction)> = match event {
            AppEvent::NewSession { name } => {
                let name = name.clone();
                Some((
                    "start a new session",
                    Box::new(move || AppEvent::NewSession { name: name.clone() }),
                ))
            }
            AppEvent::ClearUi { name } => {
                let name = name.clone();
                Some((
                    "clear this session",
                    Box::new(move || AppEvent::ClearUi { name: name.clone() }),
                ))
            }
            AppEvent::ImplementPlanInFreshSession { plan } => {
                let plan = plan.clone();
                Some((
                    "clear this session",
                    Box::new(move || AppEvent::ImplementPlanInFreshSession { plan: plan.clone() }),
                ))
            }
            AppEvent::ForkCurrentSession { name } => {
                let name = name.clone();
                Some((
                    "fork this session",
                    Box::new(move || AppEvent::ForkCurrentSession { name: name.clone() }),
                ))
            }
            AppEvent::RevertSessionForPromptEdit {
                thread_id,
                selected_cell,
                prompt,
            } => {
                let thread_id = *thread_id;
                let selected_cell = Arc::clone(selected_cell);
                let prompt = prompt.clone();
                Some((
                    "edit an earlier prompt",
                    Box::new(move || AppEvent::RevertSessionForPromptEdit {
                        thread_id,
                        selected_cell: Arc::clone(&selected_cell),
                        prompt: prompt.clone(),
                    }),
                ))
            }
            AppEvent::StartManagedWorktree { mode, name } => {
                let mode = *mode;
                let name = name.clone();
                Some((
                    "start a managed worktree",
                    Box::new(move || AppEvent::StartManagedWorktree {
                        mode,
                        name: name.clone(),
                    }),
                ))
            }
            AppEvent::ArchiveCurrentThread => Some((
                "archive this session",
                Box::new(|| AppEvent::ArchiveCurrentThread),
            )),
            AppEvent::DeleteCurrentThread => Some((
                "delete this session",
                Box::new(|| AppEvent::DeleteCurrentThread),
            )),
            AppEvent::Exit(mode) if *mode != ExitMode::Immediate => {
                let mode = *mode;
                Some(("quit Codex", Box::new(move || AppEvent::Exit(mode))))
            }
            AppEvent::Logout => Some(("log out", Box::new(|| AppEvent::Logout))),
            _ => None,
        };
        action.is_some_and(|(label, action)| {
            self.chat_widget
                .confirm_deferred_discard_app_action(label, action)
        })
    }
}
