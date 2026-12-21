// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::{HashMap, HashSet},
    io,
    path::PathBuf,
};

use crate::{
    agent::{is_in_window, running_instances, window_for_pid},
    sway::Window,
};

const CODEX_COMMAND: &str = "codex";

// These are the frames Codex uses in its terminal-title activity indicator.
const TERMINAL_TITLE_SPINNER_FRAMES: [char; 10] =
    ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

#[derive(Debug)]
pub struct ReadySession {
    pub title: String,
    pub directory: String,
    pub window_id: Option<u64>,
}

#[derive(Clone, Copy, Debug)]
enum State {
    Busy,
    Idle,
}

struct WindowStatus {
    title: String,
    directory: String,
    busy: bool,
    focused: bool,
}

pub struct Watcher {
    proc_root: PathBuf,
    states: HashMap<u64, State>,
}

impl Watcher {
    pub fn new() -> Self {
        Self::for_proc_root(PathBuf::from("/proc"))
    }

    fn for_proc_root(proc_root: PathBuf) -> Self {
        Self {
            proc_root,
            states: HashMap::new(),
        }
    }

    pub fn scan(&mut self) -> io::Result<Vec<ReadySession>> {
        let windows = crate::sway::windows().unwrap_or_default();
        self.scan_with_windows(windows.focused_pid, &windows.windows)
    }

    fn scan_with_windows(
        &mut self,
        focused_pid: Option<u32>,
        windows: &[Window],
    ) -> io::Result<Vec<ReadySession>> {
        let instances = running_instances(&self.proc_root, CODEX_COMMAND)?;
        let mut statuses = HashMap::new();
        for instance in instances.iter().filter(|instance| instance.interactive)
        {
            let Some(window) =
                window_for_pid(&self.proc_root, instance.pid, windows)
            else {
                continue;
            };
            let status =
                statuses.entry(window.id).or_insert_with(|| WindowStatus {
                    title: window.name.clone(),
                    directory: instance
                        .directory
                        .to_string_lossy()
                        .into_owned(),
                    busy: title_indicates_busy(&window.name),
                    focused: false,
                });
            status.focused |= focused_pid.is_some_and(|focused_pid| {
                is_in_window(&self.proc_root, instance.pid, focused_pid)
            });
        }

        let mut ready = Vec::new();
        let mut active = HashSet::new();
        for (window_id, status) in statuses {
            active.insert(window_id);
            let was_busy =
                matches!(self.states.get(&window_id), Some(State::Busy));
            if was_busy && !status.busy && !status.focused {
                ready.push(ReadySession {
                    title: status.title,
                    directory: status.directory,
                    window_id: Some(window_id),
                });
            }
            self.states.insert(
                window_id,
                if status.busy {
                    State::Busy
                } else {
                    State::Idle
                },
            );
        }
        self.states.retain(|id, _| active.contains(id));

        Ok(ready)
    }
}

fn title_indicates_busy(title: &str) -> bool {
    let title = title.trim_start();
    let title = title
        .strip_prefix('●')
        .map(str::trim_start)
        .unwrap_or(title);
    title
        .chars()
        .next()
        .is_some_and(|ch| TERMINAL_TITLE_SPINNER_FRAMES.contains(&ch))
}

#[cfg(test)]
mod tests {
    use std::{
        env, fs,
        path::Path,
        sync::atomic::{AtomicU32, Ordering},
    };

    use super::*;

    static NEXT_ID: AtomicU32 = AtomicU32::new(0);

    struct FakeProc {
        root: PathBuf,
    }

    impl FakeProc {
        fn new() -> Self {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let root = env::temp_dir()
                .join(format!("wakeup-codex-proc-{}-{id}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            Self { root }
        }

        fn add(
            &self,
            pid: u32,
            ppid: u32,
            comm: &str,
            state: char,
            cwd: &Path,
        ) {
            let dir = self.root.join(pid.to_string());
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("stat"),
                format!("{pid} ({comm}) {state} {ppid} 1 1"),
            )
            .unwrap();
            std::os::unix::fs::symlink(cwd, dir.join("cwd")).unwrap();
            std::os::unix::fs::symlink(
                Path::new("/usr/bin").join(comm),
                dir.join("exe"),
            )
            .unwrap();
        }

        fn remove(&self, pid: u32) {
            fs::remove_dir_all(self.root.join(pid.to_string())).unwrap();
        }

        fn watcher(&self) -> Watcher {
            Watcher::for_proc_root(self.root.clone())
        }
    }

    impl Drop for FakeProc {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn project(proc: &FakeProc) -> PathBuf {
        let project = proc.root.join("project");
        fs::create_dir_all(&project).unwrap();
        project
    }

    fn interactive_codex(proc: &FakeProc, project: &Path) {
        proc.add(5, 1, "foot", 'S', project);
        proc.add(6, 5, "bash", 'S', project);
        proc.add(10, 6, "codex", 'S', project);
    }

    fn window(pid: u32, id: u64, name: &str) -> Window {
        Window {
            pid,
            id,
            name: name.to_owned(),
        }
    }

    fn idle_title() -> &'static str {
        "codex | wakeup | Fix the bug"
    }

    fn busy_title() -> &'static str {
        "⠙ codex | wakeup | Fix the bug"
    }

    #[test]
    fn notifies_when_busy_codex_window_becomes_idle() {
        let proc = FakeProc::new();
        let project = project(&proc);
        interactive_codex(&proc, &project);
        let mut watcher = proc.watcher();

        for title in [
            busy_title(),
            "⠼ codex | wakeup | Fix the bug",
            "⠧ codex | wakeup | Fix the bug",
        ] {
            assert!(
                watcher
                    .scan_with_windows(None, &[window(5, 63, title)])
                    .unwrap()
                    .is_empty()
            );
        }

        let ready = watcher
            .scan_with_windows(None, &[window(5, 63, idle_title())])
            .unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].title, idle_title());
        assert_eq!(ready[0].directory, project.to_string_lossy());
        assert_eq!(ready[0].window_id, Some(63));
        assert!(
            watcher
                .scan_with_windows(None, &[window(5, 63, idle_title())])
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn initially_idle_window_is_not_notified() {
        let proc = FakeProc::new();
        let project = project(&proc);
        interactive_codex(&proc, &project);
        let mut watcher = proc.watcher();

        for _ in 0..2 {
            assert!(
                watcher
                    .scan_with_windows(None, &[window(5, 63, idle_title())])
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[test]
    fn recognizes_codex_spinner_frames() {
        for frame in TERMINAL_TITLE_SPINNER_FRAMES {
            assert!(title_indicates_busy(&format!(
                "{frame} codex | wakeup | Fix the bug"
            )));
        }
        assert!(title_indicates_busy("● ⠙ codex | wakeup | Fix the bug"));
        assert!(!title_indicates_busy(idle_title()));
        assert!(!title_indicates_busy(
            "[ ! ] Action Required | codex | wakeup | Fix the bug"
        ));
        assert!(!title_indicates_busy(""));
    }

    #[test]
    fn notifies_when_codex_window_requires_action() {
        let proc = FakeProc::new();
        let project = project(&proc);
        interactive_codex(&proc, &project);
        let mut watcher = proc.watcher();

        assert!(
            watcher
                .scan_with_windows(None, &[window(5, 63, busy_title())])
                .unwrap()
                .is_empty()
        );

        let action_required =
            "[ ! ] Action Required | codex | wakeup | Fix the bug";
        let ready = watcher
            .scan_with_windows(None, &[window(5, 63, action_required)])
            .unwrap();
        assert_eq!(ready.len(), 1);

        let action_required_hidden =
            "[ . ] Action Required | codex | wakeup | Fix the bug";
        assert!(
            watcher
                .scan_with_windows(
                    None,
                    &[window(5, 63, action_required_hidden)]
                )
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn ignores_codex_processes_without_an_interactive_ancestor() {
        let proc = FakeProc::new();
        let project = project(&proc);
        proc.add(10, 1, "codex", 'S', &project);
        let mut watcher = proc.watcher();

        assert!(
            watcher
                .scan_with_windows(None, &[window(10, 63, busy_title())])
                .unwrap()
                .is_empty()
        );
        assert!(
            watcher
                .scan_with_windows(None, &[window(10, 63, idle_title())])
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn requires_a_running_interactive_codex_instance() {
        let proc = FakeProc::new();
        let project = project(&proc);
        interactive_codex(&proc, &project);
        let mut watcher = proc.watcher();

        assert!(
            watcher
                .scan_with_windows(None, &[window(5, 63, busy_title())])
                .unwrap()
                .is_empty()
        );

        proc.remove(10);
        assert!(
            watcher
                .scan_with_windows(None, &[window(5, 63, idle_title())])
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn recognizes_interactive_codex_launched_through_wrapper() {
        let proc = FakeProc::new();
        let project = project(&proc);
        proc.add(5, 1, "foot", 'S', &project);
        proc.add(6, 5, "bash", 'S', &project);
        proc.add(7, 6, "ocodex", 'S', &project);
        proc.add(8, 7, "ollama", 'S', &project);
        proc.add(10, 8, "codex", 'S', &project);
        let mut watcher = proc.watcher();

        assert!(
            watcher
                .scan_with_windows(None, &[window(5, 63, busy_title())])
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            watcher
                .scan_with_windows(None, &[window(5, 63, idle_title())])
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn suppresses_notification_when_codex_window_is_focused() {
        let proc = FakeProc::new();
        let project = project(&proc);
        interactive_codex(&proc, &project);
        let mut watcher = proc.watcher();

        assert!(
            watcher
                .scan_with_windows(Some(5), &[window(5, 63, busy_title())])
                .unwrap()
                .is_empty()
        );
        assert!(
            watcher
                .scan_with_windows(Some(5), &[window(5, 63, idle_title())])
                .unwrap()
                .is_empty()
        );
        assert!(
            watcher
                .scan_with_windows(Some(99), &[window(5, 63, idle_title())])
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn notifies_when_another_window_is_focused() {
        let proc = FakeProc::new();
        let project = project(&proc);
        interactive_codex(&proc, &project);
        let mut watcher = proc.watcher();

        assert!(
            watcher
                .scan_with_windows(Some(99), &[window(5, 63, busy_title())])
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            watcher
                .scan_with_windows(Some(99), &[window(5, 63, idle_title())])
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn tracks_multiple_codex_windows_independently() {
        let proc = FakeProc::new();
        let project = project(&proc);
        proc.add(5, 1, "foot", 'S', &project);
        proc.add(6, 5, "bash", 'S', &project);
        proc.add(10, 6, "codex", 'S', &project);
        proc.add(20, 1, "foot", 'S', &project);
        proc.add(21, 20, "bash", 'S', &project);
        proc.add(22, 21, "codex", 'S', &project);
        let mut watcher = proc.watcher();
        let windows =
            [window(5, 63, busy_title()), window(20, 64, busy_title())];

        assert!(
            watcher
                .scan_with_windows(None, &windows)
                .unwrap()
                .is_empty()
        );

        let windows =
            [window(5, 63, idle_title()), window(20, 64, busy_title())];
        let ready = watcher.scan_with_windows(None, &windows).unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].window_id, Some(63));

        let windows =
            [window(5, 63, idle_title()), window(20, 64, idle_title())];
        let ready = watcher.scan_with_windows(None, &windows).unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].window_id, Some(64));
    }
}
