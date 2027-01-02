// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::{HashMap, HashSet},
    env, io,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use rusqlite::{Connection, OpenFlags};

use crate::{
    agent::{
        Instance, directory_key, is_in_window, running_instances,
        window_for_pid,
    },
    sway::Window,
};

const OPENCODE_COMMAND: &str = "opencode";

const STATUS_QUERY: &str = r#"
SELECT
    s.id,
    s.directory,
    COALESCE(s.title, ''),
    CASE
        WHEN m.type = 'idle'
         AND COALESCE((
             SELECT COUNT(*)
             FROM (
                 SELECT p.data AS data
                 FROM session_part p
                 WHERE p.message_id = a.id
                   AND p.type = 'tool'
                 UNION ALL
                 SELECT c.value AS data
                 FROM json_each(a.data, '$.content') c
                 WHERE json_extract(c.value, '$.type') = 'tool'
             ) tool
             WHERE COALESCE(json_extract(tool.data, '$.executed'), 0) = 0
               AND NOT (
                   json_extract(tool.data, '$.state.status') = 'error'
                   AND COALESCE(
                       json_extract(
                           tool.data,
                           '$.state.metadata.interrupted'
                       ),
                       0
                   ) = 1
               )
         ), 0) = 0
        THEN 1
        ELSE 0
    END,
    CASE WHEN m.type = 'idle' THEN m.id END,
    CASE
        WHEN (
            SELECT json_extract(t.data, '$.metadata.source')
            FROM session_message t
            WHERE t.session_id = s.id
              AND t.type IN ('user', 'synthetic')
            ORDER BY t.seq DESC
            LIMIT 1
        ) = 'subagent'
        THEN 1
        ELSE 0
    END
FROM session_v2 s
JOIN session_message m ON m.id = (
    SELECT m2.id
    FROM session_message m2
    WHERE m2.session_id = s.id
    ORDER BY m2.seq DESC
    LIMIT 1
)
LEFT JOIN session_message a ON a.id = (
    SELECT a2.id
    FROM session_message a2
    WHERE a2.session_id = s.id
      AND a2.type = 'assistant'
    ORDER BY a2.seq DESC
    LIMIT 1
)
WHERE s.parent_id IS NULL
  AND s.time_archived IS NULL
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
    Idle { idle_message: Option<String> },
}

struct SessionStatus {
    id: String,
    title: String,
    directory: String,
    idle: bool,
    idle_message: Option<String>,
    from_subagent: bool,
}

pub struct Watcher {
    db_path: PathBuf,
    proc_root: Option<PathBuf>,
    connection: Option<Connection>,
    states: HashMap<String, State>,
}

impl Watcher {
    pub fn new() -> Self {
        Self::for_database(discover_database(), Some(PathBuf::from("/proc")))
    }

    fn for_database(db_path: PathBuf, proc_root: Option<PathBuf>) -> Self {
        Self {
            db_path,
            proc_root,
            connection: None,
            states: HashMap::new(),
        }
    }

    #[cfg(test)]
    fn for_test(db_path: PathBuf) -> Self {
        Self::for_database(db_path, None)
    }

    #[cfg(test)]
    fn for_test_with_proc(db_path: PathBuf, proc_root: PathBuf) -> Self {
        Self::for_database(db_path, Some(proc_root))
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
        if !self.db_path.is_file() {
            return Ok(Vec::new());
        }

        let statuses = {
            let connection = self.connection()?;
            read_statuses(connection)?
        };

        let instances = match &self.proc_root {
            Some(proc_root) => Some(running_opencode_instances(proc_root)?),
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
                    idle_message: status.idle_message.clone(),
                },
                None => State::Busy,
                Some(State::Busy) if status.idle => {
                    if !session_focused && !status.from_subagent {
                        ready.push(ReadySession {
                            title: status.title.clone(),
                            directory: status.directory.clone(),
                            window_id,
                        });
                    }
                    State::Idle {
                        idle_message: status.idle_message.clone(),
                    }
                }
                Some(State::Busy) => State::Busy,
                Some(State::Idle { idle_message })
                    if status.idle && idle_message != &status.idle_message =>
                {
                    if !session_focused && !status.from_subagent {
                        ready.push(ReadySession {
                            title: status.title.clone(),
                            directory: status.directory.clone(),
                            window_id,
                        });
                    }
                    State::Idle {
                        idle_message: status.idle_message.clone(),
                    }
                }
                Some(State::Idle { idle_message }) if status.idle => {
                    State::Idle {
                        idle_message: idle_message.clone(),
                    }
                }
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

    fn connection(&mut self) -> io::Result<&Connection> {
        if self.connection.is_none() {
            let connection = Connection::open_with_flags(
                &self.db_path,
                OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .map_err(io::Error::other)?;
            connection
                .busy_timeout(Duration::from_millis(1_000))
                .map_err(io::Error::other)?;
            self.connection = Some(connection);
        }
        self.connection
            .as_ref()
            .ok_or_else(|| io::Error::other("database connection unavailable"))
    }
}

fn running_opencode_instances(proc_root: &Path) -> io::Result<Vec<Instance>> {
    running_instances(proc_root, OPENCODE_COMMAND)
}

fn session_window_id(title: &str, windows: &[&Window]) -> Option<u64> {
    let expected = terminal_title(title);
    if let Some(window) = windows.iter().find(|window| window.name == expected)
    {
        return Some(window.id);
    }
    match windows {
        [window] => Some(window.id),
        _ => None,
    }
}

fn terminal_title(title: &str) -> String {
    if title.chars().count() > 40 {
        let truncated: String = title.chars().take(37).collect();
        format!("OC | {truncated}…")
    } else {
        format!("OC | {title}")
    }
}

fn read_statuses(connection: &Connection) -> io::Result<Vec<SessionStatus>> {
    let mut statement = connection
        .prepare_cached(STATUS_QUERY)
        .map_err(io::Error::other)?;
    let rows = statement
        .query_map([], |row| {
            let idle: i64 = row.get(3)?;
            let idle_message: Option<String> = row.get(4)?;
            let from_subagent: i64 = row.get(5)?;

            Ok(SessionStatus {
                id: row.get(0)?,
                directory: row.get(1)?,
                title: row.get(2)?,
                idle: idle != 0,
                idle_message,
                from_subagent: from_subagent != 0,
            })
        })
        .map_err(io::Error::other)?;

    rows.collect::<Result<Vec<_>, _>>()
        .map_err(io::Error::other)
}

fn discover_database() -> PathBuf {
    opencode_database_path()
        .or_else(default_database_path)
        .unwrap_or_else(|| PathBuf::from("opencode.db"))
}

fn opencode_database_path() -> Option<PathBuf> {
    database_path_from_command(&["debug", "paths", "db"])
        .or_else(|| database_path_from_command(&["db", "path"]))
}

fn database_path_from_command(args: &[&str]) -> Option<PathBuf> {
    let output = Command::new("opencode").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let path = String::from_utf8(output.stdout).ok()?;
    let path = path.trim();
    if path.is_empty() {
        None
    } else {
        Some(PathBuf::from(path))
    }
}

fn default_database_path() -> Option<PathBuf> {
    let data_home =
        env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                env::var_os("HOME")
                    .map(|home| PathBuf::from(home).join(".local/share"))
            })?;
    if let Some(database) = env::var_os("OPENCODE_DB") {
        let database = PathBuf::from(database);
        if database.is_absolute() {
            return Some(database);
        }
        if database == Path::new(":memory:") {
            return None;
        }
        return Some(data_home.join(database));
    }
    Some(data_home.join("opencode").join("opencode.db"))
}

#[cfg(test)]
mod tests {
    use std::{
        cell::Cell,
        fs,
        sync::atomic::{AtomicU32, Ordering},
    };

    use super::*;

    static NEXT_ID: AtomicU32 = AtomicU32::new(0);

    struct TestDb {
        path: PathBuf,
        connection: Connection,
        next_seq: Cell<i64>,
    }

    impl TestDb {
        fn new() -> Self {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path = env::temp_dir().join(format!(
                "wakeup-opencode-{}-{id}.db",
                std::process::id()
            ));
            let _ = fs::remove_file(&path);
            let connection = Connection::open(&path).unwrap();
            connection
                .execute_batch(
                    "
                    CREATE TABLE session_v2 (
                        id TEXT PRIMARY KEY,
                        parent_id TEXT,
                        directory TEXT NOT NULL,
                        title TEXT,
                        time_archived INTEGER
                    );
                    CREATE TABLE session_message (
                        id TEXT PRIMARY KEY,
                        session_id TEXT NOT NULL,
                        type TEXT NOT NULL,
                        seq INTEGER NOT NULL,
                        time_created INTEGER NOT NULL,
                        time_updated INTEGER NOT NULL,
                        data TEXT NOT NULL
                    );
                    CREATE TABLE session_part (
                        message_id TEXT NOT NULL,
                        session_id TEXT NOT NULL,
                        ordinal INTEGER NOT NULL,
                        type TEXT NOT NULL,
                        call_id TEXT,
                        time_created INTEGER NOT NULL,
                        time_updated INTEGER NOT NULL,
                        data TEXT NOT NULL,
                        PRIMARY KEY (message_id, ordinal)
                    );
                    ",
                )
                .unwrap();
            Self {
                path,
                connection,
                next_seq: Cell::new(0),
            }
        }

        fn seq(&self) -> i64 {
            let seq = self.next_seq.get() + 1;
            self.next_seq.set(seq);
            seq
        }

        fn session(
            &self,
            id: &str,
            parent_id: Option<&str>,
            directory: &str,
            title: &str,
        ) {
            self.connection
                .execute(
                    "INSERT INTO session_v2
                     (id, parent_id, directory, title, time_archived)
                     VALUES (?1, ?2, ?3, ?4, NULL)",
                    (id, parent_id, directory, title),
                )
                .unwrap();
        }

        fn message(&self, id: &str, session: &str, created: i64, data: &str) {
            let value: serde_json::Value = serde_json::from_str(data).unwrap();
            let role = value["role"].as_str().unwrap();
            let seq = self.seq();
            self.insert_message(id, session, role, seq, created, data);
            if is_completed_assistant(&value) {
                self.insert_idle(session, created);
            }
        }

        fn insert_message(
            &self,
            id: &str,
            session: &str,
            message_type: &str,
            seq: i64,
            created: i64,
            data: &str,
        ) {
            self.connection
                .execute(
                    "INSERT INTO session_message
                     (id, session_id, type, seq, time_created, time_updated,
                      data)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6)",
                    (id, session, message_type, seq, created, data),
                )
                .unwrap();
        }

        fn insert_idle(&self, session: &str, created: i64) {
            let id = format!("idle-{}", self.seq());
            let seq = self.next_seq.get();
            let data = r#"{"outcome":"succeeded"}"#;
            self.insert_message(&id, session, "idle", seq, created, data);
        }

        fn update_message(&self, id: &str, data: &str) {
            self.connection
                .execute(
                    "UPDATE session_message SET data = ?1 WHERE id = ?2",
                    (data, id),
                )
                .unwrap();
            let value: serde_json::Value = serde_json::from_str(data).unwrap();
            if is_completed_assistant(&value) {
                let session: String = self
                    .connection
                    .query_row(
                        "SELECT session_id FROM session_message WHERE id = ?1",
                        [id],
                        |row| row.get(0),
                    )
                    .unwrap();
                self.insert_idle(&session, 1);
            }
        }

        fn tool_part(&self, id: &str, message: &str, state: &str) {
            let session: String = self
                .connection
                .query_row(
                    "SELECT session_id FROM session_message WHERE id = ?1",
                    [message],
                    |row| row.get(0),
                )
                .unwrap();
            let ordinal: i64 = self
                .connection
                .query_row(
                    "SELECT COALESCE(MAX(ordinal) + 1, 0)
                     FROM session_part
                     WHERE message_id = ?1",
                    [message],
                    |row| row.get(0),
                )
                .unwrap();
            let data =
                format!(r#"{{"type":"tool","state":{{"status":"{state}"}}}}"#);
            self.connection
                .execute(
                    "INSERT INTO session_part
                     (message_id, session_id, ordinal, type, call_id,
                      time_created, time_updated, data)
                     VALUES (?1, ?2, ?3, 'tool', ?4, 1, 1, ?5)",
                    (message, session, ordinal, id, data),
                )
                .unwrap();
        }
    }

    fn is_completed_assistant(value: &serde_json::Value) -> bool {
        value["role"].as_str() == Some("assistant")
            && value["time"]["completed"].is_number()
            && value["finish"].as_str().is_some_and(|finish| {
                finish != "tool-calls" && finish != "unknown"
            })
    }

    impl Drop for TestDb {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.path);
            let wal = format!("{}-wal", self.path.display());
            let shm = format!("{}-shm", self.path.display());
            let _ = fs::remove_file(wal);
            let _ = fs::remove_file(shm);
        }
    }

    struct FakeProc {
        root: PathBuf,
    }

    impl FakeProc {
        fn new() -> Self {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let root = env::temp_dir()
                .join(format!("wakeup-proc-{}-{id}", std::process::id()));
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

        fn set_exe(&self, pid: u32, exe: &str) {
            let link = self.root.join(pid.to_string()).join("exe");
            fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink(exe, link).unwrap();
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

    fn user_message() -> &'static str {
        r#"{"role":"user"}"#
    }

    fn assistant_message(
        parent: &str,
        finish: Option<&str>,
        completed: Option<i64>,
    ) -> String {
        let finish = finish
            .map(|finish| format!(r#""{finish}""#))
            .unwrap_or_else(|| "null".to_owned());
        let completed = completed
            .map(|completed| completed.to_string())
            .unwrap_or_else(|| "null".to_owned());
        format!(
            r#"{{"role":"assistant","parentID":"{parent}","finish":{finish},"time":{{"created":1,"completed":{completed}}}}}"#
        )
    }

    #[test]
    fn notifies_immediately_when_idle_and_unfocused() {
        let db = TestDb::new();
        db.session("root", None, "/tmp/project", "Fix the bug");
        db.message("user", "root", 1, user_message());
        db.message(
            "assistant",
            "root",
            2,
            &assistant_message("user", None, None),
        );
        let mut watcher = Watcher::for_test(db.path.clone());

        assert!(watcher.scan_at(None).unwrap().is_empty());
        db.update_message(
            "assistant",
            &assistant_message("user", Some("stop"), Some(3)),
        );

        let ready = watcher.scan_at(None).unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].title, "Fix the bug");
        assert_eq!(ready[0].directory, "/tmp/project");
        assert!(watcher.scan_at(None).unwrap().is_empty());
    }

    #[test]
    fn finds_running_opencode_instances() {
        let proc = FakeProc::new();
        let project = proc.root.join("project");
        fs::create_dir_all(&project).unwrap();
        proc.add(10, 1, "opencode", 'S', &project);
        proc.add(11, 1, "opencode", 'Z', &project);
        proc.add(12, 1, "bash", 'S', &project);

        let instances = running_opencode_instances(&proc.root).unwrap();

        assert_eq!(instances.len(), 1);
        assert_eq!(instances[0].pid, 10);
        assert_eq!(instances[0].directory, directory_key(&project));
    }

    #[test]
    fn walks_process_ancestry_to_window() {
        let proc = FakeProc::new();
        let project = proc.root.join("project");
        fs::create_dir_all(&project).unwrap();
        proc.add(5, 1, "foot", 'S', &project);
        proc.add(6, 5, "bash", 'S', &project);
        proc.add(10, 6, "opencode", 'S', &project);

        assert!(is_in_window(&proc.root, 10, 5));
        assert!(!is_in_window(&proc.root, 10, 99));
        assert!(!is_in_window(&proc.root, 10, 7));
    }

    #[test]
    fn maps_process_ancestry_to_window_id() {
        let proc = FakeProc::new();
        let project = proc.root.join("project");
        fs::create_dir_all(&project).unwrap();
        proc.add(5, 1, "foot", 'S', &project);
        proc.add(6, 5, "bash", 'S', &project);
        proc.add(10, 6, "opencode", 'S', &project);
        let windows = [Window {
            pid: 5,
            id: 63,
            name: "OC | Fix the bug".to_owned(),
        }];

        assert_eq!(
            window_for_pid(&proc.root, 10, &windows).map(|window| window.id),
            Some(63)
        );
        assert_eq!(window_for_pid(&proc.root, 10, &[]), None);
        assert_eq!(
            window_for_pid(
                &proc.root,
                10,
                &[Window {
                    pid: 99,
                    id: 7,
                    name: String::new(),
                }]
            ),
            None
        );
    }

    #[test]
    fn attaches_window_id_to_ready_session() {
        let proc = FakeProc::new();
        let project = proc.root.join("project");
        fs::create_dir_all(&project).unwrap();
        proc.add(5, 1, "foot", 'S', &project);
        proc.add(6, 5, "bash", 'S', &project);
        proc.add(10, 6, "opencode", 'S', &project);

        let db = TestDb::new();
        db.session("root", None, project.to_str().unwrap(), "Fix the bug");
        db.message("user", "root", 1, user_message());
        db.message(
            "assistant",
            "root",
            2,
            &assistant_message("user", None, None),
        );
        let mut watcher =
            Watcher::for_test_with_proc(db.path.clone(), proc.root.clone());

        assert!(watcher.scan_at(None).unwrap().is_empty());
        db.update_message(
            "assistant",
            &assistant_message("user", Some("stop"), Some(3)),
        );

        let ready = watcher
            .scan_with_windows(
                None,
                &[Window {
                    pid: 5,
                    id: 63,
                    name: "OC | Fix the bug".to_owned(),
                }],
            )
            .unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].window_id, Some(63));
    }

    #[test]
    fn disambiguates_sessions_sharing_a_directory_by_terminal_title() {
        let proc = FakeProc::new();
        let project = proc.root.join("project");
        fs::create_dir_all(&project).unwrap();
        proc.add(5, 1, "foot", 'S', &project);
        proc.add(6, 5, "bash", 'S', &project);
        proc.add(10, 6, "opencode", 'S', &project);
        proc.add(7, 1, "foot", 'S', &project);
        proc.add(8, 7, "bash", 'S', &project);
        proc.add(11, 8, "opencode", 'S', &project);

        let db = TestDb::new();
        for (id, title) in [("first", "Fix the bug"), ("second", "Run tests")] {
            db.session(id, None, project.to_str().unwrap(), title);
            db.message(&format!("{id}-user"), id, 1, user_message());
            db.message(
                &format!("{id}-assistant"),
                id,
                2,
                &assistant_message(&format!("{id}-user"), None, None),
            );
        }
        let mut watcher =
            Watcher::for_test_with_proc(db.path.clone(), proc.root.clone());

        assert!(watcher.scan_at(None).unwrap().is_empty());
        for (id, _) in [("first", "Fix the bug"), ("second", "Run tests")] {
            db.update_message(
                &format!("{id}-assistant"),
                &assistant_message(
                    &format!("{id}-user"),
                    Some("stop"),
                    Some(3),
                ),
            );
        }

        let windows = [
            Window {
                pid: 5,
                id: 63,
                name: "OC | Fix the bug".to_owned(),
            },
            Window {
                pid: 7,
                id: 64,
                name: "OC | Run tests".to_owned(),
            },
        ];
        let mut ready = watcher.scan_with_windows(None, &windows).unwrap();
        ready.sort_by(|left, right| left.title.cmp(&right.title));

        assert_eq!(ready.len(), 2);
        assert_eq!(ready[0].title, "Fix the bug");
        assert_eq!(ready[0].window_id, Some(63));
        assert_eq!(ready[1].title, "Run tests");
        assert_eq!(ready[1].window_id, Some(64));
    }

    #[test]
    fn leaves_window_unset_when_shared_directory_title_is_unknown() {
        let windows = [
            Window {
                pid: 5,
                id: 63,
                name: "OC | Fix the bug".to_owned(),
            },
            Window {
                pid: 7,
                id: 64,
                name: "OC | Run tests".to_owned(),
            },
        ];
        let candidates: Vec<&Window> = windows.iter().collect();

        assert_eq!(session_window_id("Other work", &candidates), None);
        assert_eq!(session_window_id("Other work", &[&windows[0]]), Some(63));
    }

    #[test]
    fn builds_terminal_title_with_opencode_truncation() {
        assert_eq!(terminal_title("Fix the bug"), "OC | Fix the bug");

        let forty = "a".repeat(40);
        assert_eq!(terminal_title(&forty), format!("OC | {forty}"));

        let forty_one = "a".repeat(41);
        assert_eq!(
            terminal_title(&forty_one),
            format!("OC | {}…", "a".repeat(37))
        );
    }

    #[test]
    fn does_not_notify_when_opencode_instance_quit() {
        let proc = FakeProc::new();
        let project = proc.root.join("project");
        fs::create_dir_all(&project).unwrap();
        proc.add(100, 1, "bash", 'S', &project);
        proc.add(10, 100, "opencode", 'S', &project);

        let db = TestDb::new();
        db.session("root", None, project.to_str().unwrap(), "Fix the bug");
        db.message("user", "root", 1, user_message());
        db.message(
            "assistant",
            "root",
            2,
            &assistant_message("user", None, None),
        );
        let mut watcher =
            Watcher::for_test_with_proc(db.path.clone(), proc.root.clone());

        assert!(watcher.scan_at(None).unwrap().is_empty());
        db.update_message(
            "assistant",
            &assistant_message("user", Some("stop"), Some(3)),
        );

        proc.remove(10);

        assert!(watcher.scan_at(None).unwrap().is_empty());
        assert!(watcher.scan_at(None).unwrap().is_empty());
    }

    #[test]
    fn notifies_when_opencode_instance_is_still_running() {
        let proc = FakeProc::new();
        let project = proc.root.join("project");
        fs::create_dir_all(&project).unwrap();
        proc.add(100, 1, "bash", 'S', &project);
        proc.add(10, 100, "opencode", 'S', &project);

        let db = TestDb::new();
        db.session("root", None, project.to_str().unwrap(), "Fix the bug");
        db.message("user", "root", 1, user_message());
        db.message(
            "assistant",
            "root",
            2,
            &assistant_message("user", None, None),
        );
        let mut watcher =
            Watcher::for_test_with_proc(db.path.clone(), proc.root.clone());

        assert!(watcher.scan_at(None).unwrap().is_empty());
        db.update_message(
            "assistant",
            &assistant_message("user", Some("stop"), Some(3)),
        );

        let ready = watcher.scan_at(None).unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].title, "Fix the bug");
    }

    #[test]
    fn does_not_notify_when_opencode_parent_is_not_terminal() {
        let proc = FakeProc::new();
        let project = proc.root.join("project");
        fs::create_dir_all(&project).unwrap();
        proc.add(5, 1, "foot", 'S', &project);
        proc.add(6, 5, "weiran-tinker", 'S', &project);
        proc.add(10, 6, "opencode", 'S', &project);

        let db = TestDb::new();
        db.session("root", None, project.to_str().unwrap(), "Fix the bug");
        db.message("user", "root", 1, user_message());
        db.message(
            "assistant",
            "root",
            2,
            &assistant_message("user", None, None),
        );
        let mut watcher =
            Watcher::for_test_with_proc(db.path.clone(), proc.root.clone());

        assert!(watcher.scan_at(None).unwrap().is_empty());
        db.update_message(
            "assistant",
            &assistant_message("user", Some("stop"), Some(3)),
        );

        assert!(watcher.scan_at(None).unwrap().is_empty());
    }

    #[test]
    fn notifies_when_opencode_is_launched_from_a_shell_wrapper() {
        let proc = FakeProc::new();
        let project = proc.root.join("project");
        fs::create_dir_all(&project).unwrap();
        proc.add(5, 1, "foot", 'S', &project);
        proc.add(6, 5, "code", 'S', &project);
        proc.set_exe(6, "/usr/bin/bash");
        proc.add(10, 6, "opencode", 'S', &project);

        let db = TestDb::new();
        db.session("root", None, project.to_str().unwrap(), "Fix the bug");
        db.message("user", "root", 1, user_message());
        db.message(
            "assistant",
            "root",
            2,
            &assistant_message("user", None, None),
        );
        let mut watcher =
            Watcher::for_test_with_proc(db.path.clone(), proc.root.clone());

        assert!(watcher.scan_at(None).unwrap().is_empty());
        db.update_message(
            "assistant",
            &assistant_message("user", Some("stop"), Some(3)),
        );

        let ready = watcher.scan_at(None).unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].title, "Fix the bug");
    }

    #[test]
    fn does_not_notify_when_opencode_window_is_focused() {
        let proc = FakeProc::new();
        let project = proc.root.join("project");
        fs::create_dir_all(&project).unwrap();
        proc.add(5, 1, "foot", 'S', &project);
        proc.add(6, 5, "bash", 'S', &project);
        proc.add(10, 6, "opencode", 'S', &project);

        let db = TestDb::new();
        db.session("root", None, project.to_str().unwrap(), "Fix the bug");
        db.message("user", "root", 1, user_message());
        db.message(
            "assistant",
            "root",
            2,
            &assistant_message("user", None, None),
        );
        let mut watcher =
            Watcher::for_test_with_proc(db.path.clone(), proc.root.clone());

        assert!(watcher.scan_at(Some(5)).unwrap().is_empty());
        db.update_message(
            "assistant",
            &assistant_message("user", Some("stop"), Some(3)),
        );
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
        proc.add(10, 6, "opencode", 'S', &project);

        let db = TestDb::new();
        db.session("root", None, project.to_str().unwrap(), "Fix the bug");
        db.message("user", "root", 1, user_message());
        db.message(
            "assistant",
            "root",
            2,
            &assistant_message("user", None, None),
        );
        let mut watcher =
            Watcher::for_test_with_proc(db.path.clone(), proc.root.clone());

        assert!(watcher.scan_at(Some(99)).unwrap().is_empty());
        db.update_message(
            "assistant",
            &assistant_message("user", Some("stop"), Some(3)),
        );
        let ready = watcher.scan_at(Some(99)).unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].title, "Fix the bug");
    }

    #[test]
    fn notifies_when_window_blurs_before_output_arrives() {
        let proc = FakeProc::new();
        let project = proc.root.join("project");
        fs::create_dir_all(&project).unwrap();
        proc.add(5, 1, "foot", 'S', &project);
        proc.add(6, 5, "bash", 'S', &project);
        proc.add(10, 6, "opencode", 'S', &project);

        let db = TestDb::new();
        db.session("root", None, project.to_str().unwrap(), "Fix the bug");
        db.message("user", "root", 1, user_message());
        db.message(
            "assistant",
            "root",
            2,
            &assistant_message("user", None, None),
        );
        let mut watcher =
            Watcher::for_test_with_proc(db.path.clone(), proc.root.clone());

        assert!(watcher.scan_at(Some(5)).unwrap().is_empty());
        db.update_message(
            "assistant",
            &assistant_message("user", Some("stop"), Some(3)),
        );
        let ready = watcher.scan_at(Some(99)).unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].title, "Fix the bug");
    }

    #[test]
    fn notifies_for_next_turn_after_user_input() {
        let db = TestDb::new();
        db.session("root", None, "/tmp/project", "Fix the bug");
        db.message("user", "root", 1, user_message());
        db.message(
            "assistant",
            "root",
            2,
            &assistant_message("user", None, None),
        );
        let mut watcher = Watcher::for_test(db.path.clone());

        assert!(watcher.scan_at(None).unwrap().is_empty());
        db.update_message(
            "assistant",
            &assistant_message("user", Some("stop"), Some(3)),
        );
        assert_eq!(watcher.scan_at(None).unwrap().len(), 1);

        db.message("user-2", "root", 4, user_message());
        db.message(
            "assistant-2",
            "root",
            5,
            &assistant_message("user-2", Some("stop"), Some(6)),
        );
        let ready = watcher.scan_at(None).unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].title, "Fix the bug");
        assert!(watcher.scan_at(None).unwrap().is_empty());
    }

    #[test]
    fn notifies_when_completion_happens_between_scans() {
        let db = TestDb::new();
        db.session("root", None, "/tmp/project", "Fix the bug");
        db.message("user", "root", 1, user_message());
        db.message(
            "assistant",
            "root",
            2,
            &assistant_message("user", None, None),
        );
        let mut watcher = Watcher::for_test(db.path.clone());

        assert!(watcher.scan_at(None).unwrap().is_empty());

        db.message("user-2", "root", 4, user_message());
        db.message(
            "assistant-2",
            "root",
            5,
            &assistant_message("user-2", Some("stop"), Some(6)),
        );

        let ready = watcher.scan_at(None).unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].title, "Fix the bug");
        assert!(watcher.scan_at(None).unwrap().is_empty());
    }

    #[test]
    fn initially_idle_session_is_not_notified() {
        let db = TestDb::new();
        db.session("root", None, "/tmp/project", "Already done");
        db.message("user", "root", 1, user_message());
        db.message(
            "assistant",
            "root",
            2,
            &assistant_message("user", Some("stop"), Some(3)),
        );
        let mut watcher = Watcher::for_test(db.path.clone());

        assert!(watcher.scan_at(None).unwrap().is_empty());
        assert!(watcher.scan_at(None).unwrap().is_empty());
    }

    #[test]
    fn ignores_subagent_sessions() {
        let db = TestDb::new();
        db.session("child", Some("parent"), "/tmp/project", "Subagent");
        db.message("user", "child", 1, user_message());
        db.message(
            "assistant",
            "child",
            2,
            &assistant_message("user", None, None),
        );
        let mut watcher = Watcher::for_test(db.path.clone());

        assert!(watcher.scan_at(None).unwrap().is_empty());
        db.update_message(
            "assistant",
            &assistant_message("user", Some("stop"), Some(3)),
        );

        assert!(watcher.scan_at(None).unwrap().is_empty());
    }

    #[test]
    fn does_not_notify_when_subagent_completion_ends_turn() {
        let db = TestDb::new();
        db.session("root", None, "/tmp/project", "Fix the bug");
        db.message("user", "root", 1, user_message());
        db.message(
            "assistant",
            "root",
            2,
            &assistant_message("user", None, None),
        );
        let mut watcher = Watcher::for_test(db.path.clone());

        assert!(watcher.scan_at(None).unwrap().is_empty());
        let seq = db.seq();
        db.insert_message(
            "subagent-result",
            "root",
            "synthetic",
            seq,
            3,
            r#"{"metadata":{"source":"subagent","state":"completed"},"text":"<background-result kind=\"subagent\"/>"}"#,
        );
        db.message(
            "assistant-2",
            "root",
            4,
            &assistant_message("subagent-result", Some("stop"), Some(5)),
        );

        assert!(watcher.scan_at(None).unwrap().is_empty());
        assert!(watcher.scan_at(None).unwrap().is_empty());

        db.message("user-3", "root", 6, user_message());
        db.message(
            "assistant-3",
            "root",
            7,
            &assistant_message("user-3", Some("stop"), Some(8)),
        );
        let ready = watcher.scan_at(None).unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].title, "Fix the bug");
        assert!(watcher.scan_at(None).unwrap().is_empty());
    }

    #[test]
    fn notifies_when_background_shell_command_ends_turn() {
        let db = TestDb::new();
        db.session("root", None, "/tmp/project", "Run tests");
        db.message("user", "root", 1, user_message());
        db.message(
            "assistant",
            "root",
            2,
            &assistant_message("user", None, None),
        );
        let mut watcher = Watcher::for_test(db.path.clone());

        assert!(watcher.scan_at(None).unwrap().is_empty());
        let seq = db.seq();
        db.insert_message(
            "shell-result",
            "root",
            "synthetic",
            seq,
            3,
            r#"{"metadata":{"source":"shell","state":"completed"},"text":"<background-result kind=\"shell\"/>"}"#,
        );
        db.message(
            "assistant-2",
            "root",
            4,
            &assistant_message("shell-result", Some("stop"), Some(5)),
        );

        let ready = watcher.scan_at(None).unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].title, "Run tests");
    }

    #[test]
    fn waits_for_tool_calls_to_finish() {
        let db = TestDb::new();
        db.session("root", None, "/tmp/project", "Run tests");
        db.message("user", "root", 1, user_message());
        db.message(
            "assistant",
            "root",
            2,
            &assistant_message("user", Some("stop"), Some(3)),
        );
        db.tool_part("tool", "assistant", "completed");
        let mut watcher = Watcher::for_test(db.path.clone());

        assert!(watcher.scan_at(None).unwrap().is_empty());
        db.connection
            .execute("DELETE FROM session_part WHERE call_id = 'tool'", [])
            .unwrap();

        assert_eq!(watcher.scan_at(None).unwrap().len(), 1);
    }
}
