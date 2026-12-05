// SPDX-License-Identifier: Apache-2.0

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use crate::sway::Window;

const SHELL_COMMANDS: &[&str] = &[
    "bash", "csh", "dash", "elvish", "fish", "ksh", "mksh", "nu", "sh",
    "xonsh", "zsh",
];

const TERMINAL_COMMANDS: &[&str] = &[
    "alacritty",
    "foot",
    "gnome-terminal",
    "gnome-terminal-server",
    "guake",
    "kitty",
    "konsole",
    "lxterminal",
    "qterminal",
    "rxvt",
    "screen",
    "st",
    "terminator",
    "terminology",
    "tilix",
    "tmux",
    "urxvt",
    "wezterm",
    "wezterm-gui",
    "xfce4-terminal",
    "xterm",
];

#[derive(Clone, Debug)]
pub struct Instance {
    pub pid: u32,
    pub directory: PathBuf,
    pub interactive: bool,
}

pub fn running_instances(
    proc_root: &Path,
    command: &str,
) -> io::Result<Vec<Instance>> {
    let mut instances = Vec::new();
    for entry in fs::read_dir(proc_root)? {
        let Ok(entry) = entry else {
            continue;
        };
        let Some(pid) = entry.file_name().to_string_lossy().parse::<u32>().ok()
        else {
            continue;
        };
        let path = proc_root.join(pid.to_string());
        if !is_live_agent(&path, command) {
            continue;
        }
        if let Some(directory) = process_directory(&path) {
            instances.push(Instance {
                pid,
                directory: directory_key(&directory),
                interactive: has_interactive_ancestor(proc_root, pid),
            });
        }
    }
    Ok(instances)
}

pub fn is_in_window(proc_root: &Path, pid: u32, window_pid: u32) -> bool {
    let mut current = pid;
    for _ in 0..=64 {
        if current == window_pid {
            return true;
        }
        if current <= 1 {
            return false;
        }
        let Some(parent) = process_parent(proc_root, current) else {
            return false;
        };
        if parent == current {
            return false;
        }
        current = parent;
    }
    false
}

pub fn window_for_pid<'a>(
    proc_root: &Path,
    pid: u32,
    windows: &'a [Window],
) -> Option<&'a Window> {
    let mut current = pid;
    for _ in 0..=64 {
        if let Some(window) =
            windows.iter().find(|window| window.pid == current)
        {
            return Some(window);
        }
        if current <= 1 {
            return None;
        }
        let parent = process_parent(proc_root, current)?;
        if parent == current {
            return None;
        }
        current = parent;
    }
    None
}

pub fn directory_key(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn has_interactive_ancestor(proc_root: &Path, pid: u32) -> bool {
    let mut current = pid;
    for hop in 0..=64 {
        let Some(parent) = process_parent(proc_root, current) else {
            return false;
        };
        if parent == current || parent <= 1 {
            return false;
        }
        let process = proc_root.join(parent.to_string());
        if is_shell_process(&process)
            || (hop == 0 && is_terminal_process(&process))
        {
            return true;
        }
        current = parent;
    }
    false
}

fn is_terminal_process(proc_path: &Path) -> bool {
    process_program(proc_path)
        .is_some_and(|name| TERMINAL_COMMANDS.contains(&name.as_str()))
}

fn is_shell_process(proc_path: &Path) -> bool {
    process_program(proc_path)
        .is_some_and(|name| SHELL_COMMANDS.contains(&name.as_str()))
}

fn process_program(proc_path: &Path) -> Option<String> {
    fs::read_link(proc_path.join("exe"))
        .ok()
        .and_then(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .or_else(|| process_comm(proc_path))
}

fn process_comm(proc_path: &Path) -> Option<String> {
    let data = fs::read_to_string(proc_path.join("stat")).ok()?;
    parse_stat(&data).map(|(comm, _)| comm.to_owned())
}

fn process_parent(proc_root: &Path, pid: u32) -> Option<u32> {
    let data = fs::read_to_string(proc_root.join(pid.to_string()).join("stat"))
        .ok()?;
    parse_ppid(&data)
}

fn parse_ppid(data: &str) -> Option<u32> {
    let open = data.find('(')?;
    let close = data.rfind(')')?;
    if close <= open {
        return None;
    }
    data.get(close + 1..)?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

fn is_live_agent(proc_path: &Path, command: &str) -> bool {
    let Ok(data) = fs::read_to_string(proc_path.join("stat")) else {
        return false;
    };
    let Some((comm, state)) = parse_stat(&data) else {
        return false;
    };
    comm == command && !matches!(state, 'Z' | 'X' | 'x')
}

fn parse_stat(data: &str) -> Option<(&str, char)> {
    let open = data.find('(')?;
    let close = data.rfind(')')?;
    if close <= open {
        return None;
    }
    let comm = data.get(open + 1..close)?;
    let state = data
        .get(close + 1..)?
        .split_whitespace()
        .next()?
        .chars()
        .next()?;
    Some((comm, state))
}

fn process_directory(proc_path: &Path) -> Option<PathBuf> {
    let cwd = fs::read_link(proc_path.join("cwd")).ok()?;
    let cwd = cwd.to_string_lossy();
    let cwd = cwd.strip_suffix(" (deleted)").unwrap_or(&cwd);
    Some(PathBuf::from(cwd))
}
