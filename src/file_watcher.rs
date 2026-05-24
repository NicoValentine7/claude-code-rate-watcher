use notify::{Event, EventKind, RecursiveMode, Watcher};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;

pub enum WatcherMessage {
    FileChanged,
    StatusLineUpdate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchTargetKind {
    ClaudeProjects,
    ClaudeRoot,
    CodexSessions,
    CodexArchivedSessions,
    CodexRoot,
    StatuslineParent,
}

#[derive(Debug)]
struct WatchTarget {
    #[allow(dead_code)]
    kind: WatchTargetKind,
    path: PathBuf,
    mode: RecursiveMode,
    required: bool,
}

pub fn start_watcher(sender: Sender<WatcherMessage>) -> notify::Result<impl Watcher> {
    let home_dir = match dirs::home_dir() {
        Some(home) => home,
        None => return Err(notify::Error::generic("Could not find home directory")),
    };

    let statusline_data = crate::statusline::rate_data_path();
    let targets = watch_targets(&home_dir, statusline_data.clone());

    let mut watcher = notify::recommended_watcher(move |res: Result<Event, notify::Error>| {
        if let Ok(event) = res {
            if is_change_event(&event.kind) {
                if should_forward_statusline_update(&event, statusline_data.as_deref()) {
                    let _ = sender.send(WatcherMessage::StatusLineUpdate);
                    return;
                }

                if should_forward_session_update(&event) {
                    let _ = sender.send(WatcherMessage::FileChanged);
                }
            }
        }
    })?;

    let mut watched_any = false;

    for target in targets {
        match watcher.watch(&target.path, target.mode) {
            Ok(()) => watched_any = true,
            Err(err) if target.required => return Err(err),
            Err(_) => {}
        }
    }

    if !watched_any {
        return Err(notify::Error::generic(
            "Could not find Claude or Codex session directories",
        ));
    }

    Ok(watcher)
}

fn is_change_event(kind: &EventKind) -> bool {
    matches!(
        kind,
        EventKind::Any | EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
    )
}

fn should_forward_statusline_update(event: &Event, statusline_data: Option<&Path>) -> bool {
    let Some(statusline_data) = statusline_data else {
        return false;
    };

    event
        .paths
        .iter()
        .any(|path| path == statusline_data || path.file_name() == statusline_data.file_name())
}

fn should_forward_session_update(event: &Event) -> bool {
    event.paths.iter().any(|path| is_jsonl_path(path))
}

fn is_jsonl_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension == "jsonl")
}

fn watch_targets(home_dir: &Path, statusline_data: Option<PathBuf>) -> Vec<WatchTarget> {
    let mut targets = Vec::new();
    let projects_dir = home_dir.join(".claude").join("projects");
    let claude_dir = home_dir.join(".claude");
    let codex_sessions_dir = home_dir.join(".codex").join("sessions");
    let codex_archived_sessions_dir = home_dir.join(".codex").join("archived_sessions");
    let codex_dir = home_dir.join(".codex");

    if claude_dir.exists() {
        targets.push(WatchTarget {
            kind: WatchTargetKind::ClaudeRoot,
            path: claude_dir.clone(),
            mode: RecursiveMode::NonRecursive,
            required: false,
        });
    }

    if projects_dir.exists() {
        targets.push(WatchTarget {
            kind: WatchTargetKind::ClaudeProjects,
            path: projects_dir,
            mode: RecursiveMode::Recursive,
            required: true,
        });
    }

    if codex_sessions_dir.exists() {
        targets.push(WatchTarget {
            kind: WatchTargetKind::CodexSessions,
            path: codex_sessions_dir,
            mode: RecursiveMode::Recursive,
            required: true,
        });
    }

    if codex_dir.exists() {
        targets.push(WatchTarget {
            kind: WatchTargetKind::CodexRoot,
            path: codex_dir,
            mode: RecursiveMode::NonRecursive,
            required: false,
        });
    }

    if codex_archived_sessions_dir.exists() {
        targets.push(WatchTarget {
            kind: WatchTargetKind::CodexArchivedSessions,
            path: codex_archived_sessions_dir,
            mode: RecursiveMode::NonRecursive,
            required: true,
        });
    }

    if let Some(sl_path) = statusline_data {
        if let Some(parent) = sl_path.parent() {
            if parent.exists() {
                let parent_path = parent.to_path_buf();
                if !targets.iter().any(|target| target.path == parent_path) {
                    targets.push(WatchTarget {
                        kind: WatchTargetKind::StatuslineParent,
                        path: parent_path,
                        mode: RecursiveMode::NonRecursive,
                        required: false,
                    });
                }
            }
        }
    }

    targets
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watch_targets_include_all_existing_rate_sources() {
        let root = test_home("all-sources");
        let claude_projects = root.join(".claude").join("projects");
        let claude_status = root.join(".claude").join("ccrw-rate-data.json");
        let codex_sessions = root.join(".codex").join("sessions");
        let codex_archived_sessions = root.join(".codex").join("archived_sessions");
        std::fs::create_dir_all(&claude_projects).unwrap();
        std::fs::create_dir_all(&codex_sessions).unwrap();
        std::fs::create_dir_all(&codex_archived_sessions).unwrap();

        let targets = watch_targets(&root, Some(claude_status));

        assert_target(
            &targets,
            WatchTargetKind::ClaudeRoot,
            &root.join(".claude"),
            RecursiveMode::NonRecursive,
            false,
        );
        assert_target(
            &targets,
            WatchTargetKind::ClaudeProjects,
            &claude_projects,
            RecursiveMode::Recursive,
            true,
        );
        assert_target(
            &targets,
            WatchTargetKind::CodexSessions,
            &codex_sessions,
            RecursiveMode::Recursive,
            true,
        );
        assert_target(
            &targets,
            WatchTargetKind::CodexArchivedSessions,
            &codex_archived_sessions,
            RecursiveMode::NonRecursive,
            true,
        );
        assert_target(
            &targets,
            WatchTargetKind::CodexRoot,
            &root.join(".codex"),
            RecursiveMode::NonRecursive,
            false,
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn watch_targets_skip_missing_directories() {
        let root = test_home("missing-sources");
        std::fs::create_dir_all(root.join(".codex").join("sessions")).unwrap();

        let targets = watch_targets(&root, None);

        assert_target(
            &targets,
            WatchTargetKind::CodexSessions,
            &root.join(".codex").join("sessions"),
            RecursiveMode::Recursive,
            true,
        );
        assert_target(
            &targets,
            WatchTargetKind::CodexRoot,
            &root.join(".codex"),
            RecursiveMode::NonRecursive,
            false,
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn forwards_jsonl_modify_events() {
        let event = Event::new(EventKind::Modify(notify::event::ModifyKind::Data(
            notify::event::DataChange::Content,
        )))
        .add_path(PathBuf::from("/tmp/session.jsonl"));

        assert!(is_change_event(&event.kind));
        assert!(should_forward_session_update(&event));
    }

    #[test]
    fn skips_non_jsonl_session_events() {
        let event = Event::new(EventKind::Modify(notify::event::ModifyKind::Data(
            notify::event::DataChange::Content,
        )))
        .add_path(PathBuf::from("/tmp/session.tmp"));

        assert!(is_change_event(&event.kind));
        assert!(!should_forward_session_update(&event));
    }

    #[test]
    fn forwards_statusline_atomic_rename_events() {
        let statusline = PathBuf::from("/tmp/ccrw-rate-data.json");
        let event = Event::new(EventKind::Modify(notify::event::ModifyKind::Name(
            notify::event::RenameMode::Both,
        )))
        .add_path(PathBuf::from("/tmp/.ccrw-rate-data.json.tmp"))
        .add_path(statusline.clone());

        assert!(should_forward_statusline_update(&event, Some(&statusline)));
    }

    fn assert_target(
        targets: &[WatchTarget],
        kind: WatchTargetKind,
        path: &Path,
        mode: RecursiveMode,
        required: bool,
    ) {
        let target = targets
            .iter()
            .find(|target| target.kind == kind)
            .expect("missing watch target");
        assert_eq!(target.path, path);
        assert_eq!(
            matches!(target.mode, RecursiveMode::Recursive),
            matches!(mode, RecursiveMode::Recursive)
        );
        assert_eq!(target.required, required);
    }

    fn test_home(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "ccrw-watch-targets-{}-{}",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        path
    }
}
