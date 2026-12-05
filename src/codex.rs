// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::{HashMap, HashSet},
    env, fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

use rusqlite::{Connection, OpenFlags};

use crate::{
    agent::{directory_key, is_in_window, running_instances, window_for_pid},
    sway::Window,
};

const CODEX_COMMAND: &str = "codex";
const STATE_DB_PREFIX: &str = "state_";
const HISTORY_DB_PREFIX: &str = "thread_history_";
const SQLITE_SUFFIX: &str = ".sqlite";

const THREADS_QUERY: &str = r#"
SELECT id, cwd, title
FROM threads
WHERE archived = 0
  AND source = 'cli'
  AND (originator IS NULL OR originator = 'codex-tui')
"#;

const LATEST_TURNS_QUERY: &str = r#"
SELECT turn.thread_id, turn.turn_id, turn.status
FROM thread_turns turn
JOIN (
    SELECT thread_id, MAX(rollout_ordinal) AS latest_ordinal
    FROM thread_turns
    GROUP BY thread_id
) latest
  ON latest.thread_id = turn.thread_id
 AND latest.latest_ordinal = turn.rollout_ordinal
"#;

#[derive(Debug)]
pub struct ReadySession {
    pub title: String,
    pub directory: String,
    pub window_id: Option<u64>,
}

#[derive(Clone, Debug)]
enum State {
    Busy,
    Idle { turn_id: String },
}

struct SessionStatus {
    id: String,
    title: String,
    directory: String,
    turn_id: String,
    idle: bool,
}

struct ThreadRow {
    id: String,
    title: String,
    directory: String,
}

struct LatestTurn {
    turn_id: String,
    status: String,
}

pub struct Watcher {
    codex_home: Option<PathBuf>,
    state_path: Option<PathBuf>,
    history_path: Option<PathBuf>,
    proc_root: Option<PathBuf>,
    state_connection: Option<Connection>,
    history_connection: Option<Connection>,
    states: HashMap<String, State>,
}

impl Watcher {
    pub fn new() -> Self {
        Self::for_home(discover_codex_home(), Some(PathBuf::from("/proc")))
    }

    fn for_home(
        codex_home: Option<PathBuf>,
        proc_root: Option<PathBuf>,
    ) -> Self {
        let state_path = codex_home
            .as_deref()
            .and_then(|home| discover_database(home, STATE_DB_PREFIX));
        let history_path = codex_home
            .as_deref()
            .and_then(|home| discover_database(home, HISTORY_DB_PREFIX));
        Self {
            codex_home,
            state_path,
            history_path,
            proc_root,
            state_connection: None,
            history_connection: None,
            states: HashMap::new(),
        }
    }

    #[cfg(test)]
    fn for_databases(
        state_path: PathBuf,
        history_path: PathBuf,
        proc_root: Option<PathBuf>,
    ) -> Self {
        Self {
            codex_home: None,
            state_path: Some(state_path),
            history_path: Some(history_path),
            proc_root,
            state_connection: None,
            history_connection: None,
            states: HashMap::new(),
        }
    }

    pub fn scan(&mut self) -> io::Result<Vec<ReadySession>> {
        let windows = crate::sway::windows().unwrap_or_default();
        self.scan_with_windows(windows.focused_pid, &windows.windows)
    }

    #[cfg(test)]
    fn scan_at(
        &mut self,
        focused_window: Option<u32>,
    ) -> io::Result<Vec<ReadySession>> {
        self.scan_with_windows(focused_window, &[])
    }

    fn scan_with_windows(
        &mut self,
        focused_window: Option<u32>,
        windows: &[Window],
    ) -> io::Result<Vec<ReadySession>> {
        self.refresh_database_paths();
        let statuses = match self.read_statuses() {
            Ok(statuses) => statuses,
            Err(error) => {
                self.state_connection = None;
                self.history_connection = None;
                return Err(error);
            }
        };

        let instances = match &self.proc_root {
            Some(proc_root) => {
                Some(running_instances(proc_root, CODEX_COMMAND)?)
            }
            None => None,
        };

        let focused_directories =
            match (&instances, &self.proc_root, focused_window) {
                (Some(instances), Some(proc_root), Some(window_pid)) => {
                    instances
                        .iter()
                        .filter(|instance| {
                            instance.interactive
                                && is_in_window(
                                    proc_root,
                                    instance.pid,
                                    window_pid,
                                )
                        })
                        .map(|instance| instance.directory.clone())
                        .collect::<HashSet<_>>()
                }
                _ => HashSet::new(),
            };

        let mut windows_by_directory: HashMap<PathBuf, Vec<&Window>> =
            HashMap::new();
        if let (Some(instances), Some(proc_root)) =
            (&instances, &self.proc_root)
        {
            for instance in
                instances.iter().filter(|instance| instance.interactive)
            {
                if let Some(window) =
                    window_for_pid(proc_root, instance.pid, windows)
                {
                    let candidates = windows_by_directory
                        .entry(instance.directory.clone())
                        .or_default();
                    if !candidates.iter().any(|known| known.id == window.id) {
                        candidates.push(window);
                    }
                }
            }
        }

        let mut ready = Vec::new();
        let mut active = HashSet::new();
        for status in statuses {
            active.insert(status.id.clone());
            let directory = directory_key(Path::new(&status.directory));
            let session_focused = focused_directories.contains(&directory);
            let window_id =
                windows_by_directory.get(&directory).and_then(|candidates| {
                    session_window_id(&status.title, candidates)
                });
            let next = match self.states.get(&status.id) {
                None if status.idle => State::Idle {
                    turn_id: status.turn_id.clone(),
                },
                None => State::Busy,
                Some(State::Busy) if status.idle => {
                    if !session_focused {
                        ready.push(ReadySession {
                            title: status.title.clone(),
                            directory: status.directory.clone(),
                            window_id,
                        });
                    }
                    State::Idle {
                        turn_id: status.turn_id.clone(),
                    }
                }
                Some(State::Busy) => State::Busy,
                Some(State::Idle { turn_id })
                    if status.idle && turn_id != &status.turn_id =>
                {
                    if !session_focused {
                        ready.push(ReadySession {
                            title: status.title.clone(),
                            directory: status.directory.clone(),
                            window_id,
                        });
                    }
                    State::Idle {
                        turn_id: status.turn_id.clone(),
                    }
                }
                Some(State::Idle { turn_id }) if status.idle => State::Idle {
                    turn_id: turn_id.clone(),
                },
                Some(State::Idle { .. }) => State::Busy,
            };
            self.states.insert(status.id, next);
        }
        self.states.retain(|id, _| active.contains(id));

        if let Some(instances) = instances {
            let running: HashSet<PathBuf> = instances
                .into_iter()
                .filter(|instance| instance.interactive)
                .map(|instance| instance.directory)
                .collect();
            ready.retain(|session| {
                running.contains(&directory_key(Path::new(&session.directory)))
            });
        }
        Ok(ready)
    }

    fn refresh_database_paths(&mut self) {
        let Some(codex_home) = self.codex_home.as_deref() else {
            return;
        };
        let state_path = discover_database(codex_home, STATE_DB_PREFIX);
        let history_path = discover_database(codex_home, HISTORY_DB_PREFIX);
        if state_path != self.state_path {
            self.state_path = state_path;
            self.state_connection = None;
            self.states.clear();
        }
        if history_path != self.history_path {
            self.history_path = history_path;
            self.history_connection = None;
            self.states.clear();
        }
    }

    fn read_statuses(&mut self) -> io::Result<Vec<SessionStatus>> {
        let (Some(state_path), Some(history_path)) =
            (&self.state_path, &self.history_path)
        else {
            return Ok(Vec::new());
        };
        if self.state_connection.is_none() {
            self.state_connection = Some(open_read_only(state_path)?);
        }
        if self.history_connection.is_none() {
            self.history_connection = Some(open_read_only(history_path)?);
        }

        let threads =
            read_threads(self.state_connection.as_ref().ok_or_else(|| {
                io::Error::other("Codex state DB unavailable")
            })?)?;
        let mut turns =
            read_latest_turns(self.history_connection.as_ref().ok_or_else(
                || io::Error::other("Codex history DB unavailable"),
            )?)?;

        let mut statuses = Vec::new();
        for thread in threads {
            let Some(turn) = turns.remove(&thread.id) else {
                continue;
            };
            statuses.push(SessionStatus {
                id: thread.id,
                title: display_title(&thread.title, &thread.directory),
                directory: thread.directory,
                idle: matches!(
                    turn.status.as_str(),
                    "completed" | "interrupted" | "failed"
                ),
                turn_id: turn.turn_id,
            });
        }
        Ok(statuses)
    }
}

fn open_read_only(path: &Path) -> io::Result<Connection> {
    let connection =
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(io::Error::other)?;
    connection
        .busy_timeout(Duration::from_millis(1_000))
        .map_err(io::Error::other)?;
    Ok(connection)
}

fn read_threads(connection: &Connection) -> io::Result<Vec<ThreadRow>> {
    let mut statement = connection
        .prepare_cached(THREADS_QUERY)
        .map_err(io::Error::other)?;
    let rows = statement
        .query_map([], |row| {
            Ok(ThreadRow {
                id: row.get(0)?,
                directory: row.get(1)?,
                title: row.get(2)?,
            })
        })
        .map_err(io::Error::other)?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(io::Error::other)
}

fn read_latest_turns(
    connection: &Connection,
) -> io::Result<HashMap<String, LatestTurn>> {
    let mut statement = connection
        .prepare_cached(LATEST_TURNS_QUERY)
        .map_err(io::Error::other)?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                LatestTurn {
                    turn_id: row.get(1)?,
                    status: row.get(2)?,
                },
            ))
        })
        .map_err(io::Error::other)?;
    rows.collect::<Result<HashMap<_, _>, _>>()
        .map_err(io::Error::other)
}

fn display_title(title: &str, directory: &str) -> String {
    let title = title.trim();
    if !title.is_empty() {
        return title.to_owned();
    }
    Path::new(directory)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| directory.to_owned())
}

fn session_window_id(title: &str, windows: &[&Window]) -> Option<u64> {
    match windows {
        [] => None,
        [window] => Some(window.id),
        _ => windows
            .iter()
            .find(|window| window_title_matches(&window.name, title))
            .map(|window| window.id),
    }
}

fn window_title_matches(window_title: &str, session_title: &str) -> bool {
    let window_title = window_title.trim();
    let session_title = session_title.trim();
    !window_title.is_empty()
        && !session_title.is_empty()
        && (window_title.contains(session_title)
            || session_title.contains(window_title))
}

fn discover_codex_home() -> Option<PathBuf> {
    env::var_os("CODEX_HOME").map(PathBuf::from).or_else(|| {
        env::var_os("HOME").map(|home| PathBuf::from(home).join(".codex"))
    })
}

fn discover_database(root: &Path, prefix: &str) -> Option<PathBuf> {
    let sqlite_dir = root.join("sqlite");
    [root.to_path_buf(), sqlite_dir]
        .into_iter()
        .filter_map(|directory| newest_versioned_database(&directory, prefix))
        .max_by_key(|(version, _)| *version)
        .map(|(_, path)| path)
}

fn newest_versioned_database(
    directory: &Path,
    prefix: &str,
) -> Option<(u64, PathBuf)> {
    fs::read_dir(directory)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_str()?;
            let version = name
                .strip_prefix(prefix)?
                .strip_suffix(SQLITE_SUFFIX)?
                .parse::<u64>()
                .ok()?;
            Some((version, entry.path()))
        })
        .max_by_key(|(version, _)| *version)
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        sync::atomic::{AtomicU32, Ordering},
    };

    use super::*;

    static NEXT_ID: AtomicU32 = AtomicU32::new(0);

    struct TestDatabases {
        state_path: PathBuf,
        history_path: PathBuf,
        state: Connection,
        history: Connection,
    }

    impl TestDatabases {
        fn new() -> Self {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let state_path = env::temp_dir().join(format!(
                "wakeup-codex-state-{}-{id}.sqlite",
                std::process::id()
            ));
            let history_path = env::temp_dir().join(format!(
                "wakeup-codex-history-{}-{id}.sqlite",
                std::process::id()
            ));
            let _ = fs::remove_file(&state_path);
            let _ = fs::remove_file(&history_path);

            let state = Connection::open(&state_path).unwrap();
            state
                .execute_batch(
                    "
                    CREATE TABLE threads (
                        id TEXT PRIMARY KEY,
                        archived INTEGER NOT NULL,
                        source TEXT NOT NULL,
                        originator TEXT,
                        cwd TEXT NOT NULL,
                        title TEXT NOT NULL
                    );
                    ",
                )
                .unwrap();
            let history = Connection::open(&history_path).unwrap();
            history
                .execute_batch(
                    "
                    CREATE TABLE thread_turns (
                        thread_id TEXT NOT NULL,
                        turn_id TEXT NOT NULL,
                        rollout_ordinal INTEGER NOT NULL,
                        status TEXT NOT NULL,
                        PRIMARY KEY (thread_id, turn_id)
                    );
                    ",
                )
                .unwrap();
            Self {
                state_path,
                history_path,
                state,
                history,
            }
        }

        fn thread(&self, id: &str, source: &str, directory: &str, title: &str) {
            self.thread_with_originator(
                id,
                source,
                "codex-tui",
                directory,
                title,
            );
        }

        fn thread_with_originator(
            &self,
            id: &str,
            source: &str,
            originator: &str,
            directory: &str,
            title: &str,
        ) {
            self.state
                .execute(
                    "INSERT INTO threads
                     (id, archived, source, originator, cwd, title)
                     VALUES (?1, 0, ?2, ?3, ?4, ?5)",
                    (id, source, originator, directory, title),
                )
                .unwrap();
        }

        fn turn(&self, thread: &str, turn: &str, ordinal: i64, status: &str) {
            self.history
                .execute(
                    "INSERT INTO thread_turns
                     (thread_id, turn_id, rollout_ordinal, status)
                     VALUES (?1, ?2, ?3, ?4)",
                    (thread, turn, ordinal, status),
                )
                .unwrap();
        }

        fn update_turn(&self, thread: &str, turn: &str, status: &str) {
            self.history
                .execute(
                    "UPDATE thread_turns
                     SET status = ?1
                     WHERE thread_id = ?2 AND turn_id = ?3",
                    (status, thread, turn),
                )
                .unwrap();
        }

        fn watcher(&self) -> Watcher {
            Watcher::for_databases(
                self.state_path.clone(),
                self.history_path.clone(),
                None,
            )
        }
    }

    impl Drop for TestDatabases {
        fn drop(&mut self) {
            for path in [&self.state_path, &self.history_path] {
                let _ = fs::remove_file(path);
                let _ = fs::remove_file(format!("{}-wal", path.display()));
                let _ = fs::remove_file(format!("{}-shm", path.display()));
            }
        }
    }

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
    }

    impl Drop for FakeProc {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn notifies_when_in_progress_turn_completes() {
        let db = TestDatabases::new();
        db.thread("root", "cli", "/tmp/project", "Fix the bug");
        db.turn("root", "turn-1", 1, "inProgress");
        let mut watcher = db.watcher();

        assert!(watcher.scan_at(None).unwrap().is_empty());
        db.update_turn("root", "turn-1", "completed");

        let ready = watcher.scan_at(None).unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].title, "Fix the bug");
        assert_eq!(ready[0].directory, "/tmp/project");
        assert!(watcher.scan_at(None).unwrap().is_empty());
    }

    #[test]
    fn initially_completed_turn_is_not_notified() {
        let db = TestDatabases::new();
        db.thread("root", "cli", "/tmp/project", "Already done");
        db.turn("root", "turn-1", 1, "completed");
        let mut watcher = db.watcher();

        assert!(watcher.scan_at(None).unwrap().is_empty());
        assert!(watcher.scan_at(None).unwrap().is_empty());
    }

    #[test]
    fn notifies_when_new_turn_completes_between_scans() {
        let db = TestDatabases::new();
        db.thread("root", "cli", "/tmp/project", "Fix the bug");
        db.turn("root", "turn-1", 1, "completed");
        let mut watcher = db.watcher();

        assert!(watcher.scan_at(None).unwrap().is_empty());
        db.turn("root", "turn-2", 2, "completed");

        let ready = watcher.scan_at(None).unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].title, "Fix the bug");
    }

    #[test]
    fn waits_for_the_latest_turn_to_finish() {
        let db = TestDatabases::new();
        db.thread("root", "cli", "/tmp/project", "Fix the bug");
        db.turn("root", "turn-1", 1, "inProgress");
        let mut watcher = db.watcher();

        assert!(watcher.scan_at(None).unwrap().is_empty());
        db.update_turn("root", "turn-1", "completed");
        db.turn("root", "turn-2", 2, "inProgress");
        assert!(watcher.scan_at(None).unwrap().is_empty());

        db.update_turn("root", "turn-2", "completed");
        assert_eq!(watcher.scan_at(None).unwrap().len(), 1);
    }

    #[test]
    fn ignores_non_interactive_codex_sources() {
        let db = TestDatabases::new();
        db.thread(
            "subagent",
            r#"{"subagent":{"other":"guardian"}}"#,
            "/tmp/project",
            "Guardian review",
        );
        db.turn("subagent", "turn-1", 1, "inProgress");
        let mut watcher = db.watcher();

        assert!(watcher.scan_at(None).unwrap().is_empty());
        db.update_turn("subagent", "turn-1", "completed");
        assert!(watcher.scan_at(None).unwrap().is_empty());
    }

    #[test]
    fn ignores_codex_exec_sessions() {
        let db = TestDatabases::new();
        db.thread_with_originator(
            "exec",
            "cli",
            "codex_exec",
            "/tmp/project",
            "Run in automation",
        );
        db.turn("exec", "turn-1", 1, "inProgress");
        let mut watcher = db.watcher();

        assert!(watcher.scan_at(None).unwrap().is_empty());
        db.update_turn("exec", "turn-1", "completed");
        assert!(watcher.scan_at(None).unwrap().is_empty());
    }

    #[test]
    fn requires_a_running_interactive_codex_instance() {
        let proc = FakeProc::new();
        let project = proc.root.join("project");
        fs::create_dir_all(&project).unwrap();
        proc.add(5, 1, "foot", 'S', &project);
        proc.add(6, 5, "bash", 'S', &project);
        proc.add(10, 6, "codex", 'S', &project);

        let db = TestDatabases::new();
        db.thread("root", "cli", project.to_str().unwrap(), "Fix the bug");
        db.turn("root", "turn-1", 1, "inProgress");
        let mut watcher = Watcher::for_databases(
            db.state_path.clone(),
            db.history_path.clone(),
            Some(proc.root.clone()),
        );

        assert!(watcher.scan_at(None).unwrap().is_empty());
        db.update_turn("root", "turn-1", "completed");
        assert_eq!(watcher.scan_at(None).unwrap().len(), 1);

        proc.remove(10);
        assert!(watcher.scan_at(None).unwrap().is_empty());
    }

    #[test]
    fn recognizes_interactive_codex_launched_through_wrapper() {
        let proc = FakeProc::new();
        let project = proc.root.join("project");
        fs::create_dir_all(&project).unwrap();
        proc.add(5, 1, "foot", 'S', &project);
        proc.add(6, 5, "bash", 'S', &project);
        proc.add(7, 6, "ocodex", 'S', &project);
        proc.add(8, 7, "ollama", 'S', &project);
        proc.add(10, 8, "codex", 'S', &project);

        let db = TestDatabases::new();
        db.thread("root", "cli", project.to_str().unwrap(), "Fix the bug");
        db.turn("root", "turn-1", 1, "inProgress");
        let mut watcher = Watcher::for_databases(
            db.state_path.clone(),
            db.history_path.clone(),
            Some(proc.root.clone()),
        );

        assert!(watcher.scan_at(None).unwrap().is_empty());
        db.update_turn("root", "turn-1", "completed");
        assert_eq!(watcher.scan_at(None).unwrap().len(), 1);
    }

    #[test]
    fn suppresses_notification_when_codex_window_is_focused() {
        let proc = FakeProc::new();
        let project = proc.root.join("project");
        fs::create_dir_all(&project).unwrap();
        proc.add(5, 1, "foot", 'S', &project);
        proc.add(6, 5, "bash", 'S', &project);
        proc.add(10, 6, "codex", 'S', &project);

        let db = TestDatabases::new();
        db.thread("root", "cli", project.to_str().unwrap(), "Fix the bug");
        db.turn("root", "turn-1", 1, "inProgress");
        let mut watcher = Watcher::for_databases(
            db.state_path.clone(),
            db.history_path.clone(),
            Some(proc.root.clone()),
        );

        assert!(watcher.scan_at(Some(5)).unwrap().is_empty());
        db.update_turn("root", "turn-1", "completed");
        assert!(watcher.scan_at(Some(5)).unwrap().is_empty());
        assert!(watcher.scan_at(Some(99)).unwrap().is_empty());
    }

    #[test]
    fn notifies_when_another_window_is_focused() {
        let proc = FakeProc::new();
        let project = proc.root.join("project");
        fs::create_dir_all(&project).unwrap();
        proc.add(5, 1, "foot", 'S', &project);
        proc.add(6, 5, "bash", 'S', &project);
        proc.add(10, 6, "codex", 'S', &project);

        let db = TestDatabases::new();
        db.thread("root", "cli", project.to_str().unwrap(), "Fix the bug");
        db.turn("root", "turn-1", 1, "inProgress");
        let mut watcher = Watcher::for_databases(
            db.state_path.clone(),
            db.history_path.clone(),
            Some(proc.root.clone()),
        );

        assert!(watcher.scan_at(Some(99)).unwrap().is_empty());
        db.update_turn("root", "turn-1", "completed");
        assert_eq!(watcher.scan_at(Some(99)).unwrap().len(), 1);
    }

    #[test]
    fn attaches_window_id_to_ready_session() {
        let proc = FakeProc::new();
        let project = proc.root.join("project");
        fs::create_dir_all(&project).unwrap();
        proc.add(5, 1, "foot", 'S', &project);
        proc.add(6, 5, "bash", 'S', &project);
        proc.add(10, 6, "codex", 'S', &project);

        let db = TestDatabases::new();
        db.thread("root", "cli", project.to_str().unwrap(), "Fix the bug");
        db.turn("root", "turn-1", 1, "inProgress");
        let mut watcher = Watcher::for_databases(
            db.state_path.clone(),
            db.history_path.clone(),
            Some(proc.root.clone()),
        );

        assert!(watcher.scan_at(None).unwrap().is_empty());
        db.update_turn("root", "turn-1", "completed");
        let ready = watcher
            .scan_with_windows(
                None,
                &[Window {
                    pid: 5,
                    id: 63,
                    name: "project".to_owned(),
                }],
            )
            .unwrap();

        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].window_id, Some(63));
    }

    #[test]
    fn discovers_newest_versioned_databases() {
        let root = env::temp_dir().join(format!(
            "wakeup-codex-discovery-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("state_4.sqlite"), "").unwrap();
        fs::write(root.join("state_12.sqlite"), "").unwrap();
        fs::write(root.join("thread_history_2.sqlite"), "").unwrap();
        fs::write(root.join("thread_history_8.sqlite"), "").unwrap();

        assert_eq!(
            discover_database(&root, STATE_DB_PREFIX),
            Some(root.join("state_12.sqlite"))
        );
        assert_eq!(
            discover_database(&root, HISTORY_DB_PREFIX),
            Some(root.join("thread_history_8.sqlite"))
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn treats_interrupted_and_failed_turns_as_idle() {
        for status in ["interrupted", "failed"] {
            let db = TestDatabases::new();
            db.thread("root", "cli", "/tmp/project", "Fix the bug");
            db.turn("root", "turn-1", 1, "inProgress");
            let mut watcher = db.watcher();

            assert!(watcher.scan_at(None).unwrap().is_empty());
            db.update_turn("root", "turn-1", status);
            assert_eq!(watcher.scan_at(None).unwrap().len(), 1);
        }
    }
}
