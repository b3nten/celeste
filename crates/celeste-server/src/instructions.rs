//! Preloaded `AGENTS.md` instructions for the system prompt.
//!
//! Two files are considered when a thread opens: `AGENTS.md` in the celeste
//! config directory (user instructions, sent first) and `AGENTS.md` at the
//! root of the session's workspace (project instructions). Both are read once
//! and fixed for the thread's lifetime, so the system prompt stays as
//! cache-stable as the rest of the session context.

use std::{fs, io::Read, path::Path};

use celeste_tools::Workspace;

const AGENTS_FILE: &str = "AGENTS.md";
/// Maximum characters taken from each file. A larger file is cut at a
/// character boundary and marked with its full path.
const MAX_CHARS: usize = 40_000;

/// The instruction blocks to place between the persona and the environment
/// block in the system prompt. Empty when neither file exists or has content.
pub(crate) fn system_block(config_dir: &Path, workspace_root: Option<&Path>) -> String {
    let mut blocks = Vec::new();
    let global = config_dir.join(AGENTS_FILE);
    if let Some(content) = read_global(&global)
        && let Some(block) = render("user_instructions", &global, content)
    {
        blocks.push(block);
    }
    if let Some(root) = workspace_root {
        let path = root.join(AGENTS_FILE);
        if let Some(content) = read_workspace(root)
            && let Some(block) = render("project_instructions", &path, content)
        {
            blocks.push(block);
        }
    }
    blocks.join("\n\n")
}

fn read_global(path: &Path) -> Option<String> {
    let file = fs::File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    // The first MAX_CHARS characters take at most MAX_CHARS * 4 bytes in
    // UTF-8, so reading that much is enough to decide whether to truncate
    // without loading an arbitrarily large file.
    let mut bytes = Vec::new();
    file.take((MAX_CHARS * 4) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn read_workspace(root: &Path) -> Option<String> {
    let workspace = Workspace::new(root).ok()?;
    // The workspace reader refuses symlinks, hard links and paths outside the
    // root, so the repository cannot point AGENTS.md at something it should
    // not be able to read here.
    workspace.read(AGENTS_FILE).ok()
}

fn render(tag: &str, path: &Path, content: String) -> Option<String> {
    let content = content.trim();
    if content.is_empty() {
        return None;
    }
    let text = match content.char_indices().nth(MAX_CHARS) {
        Some((cut, _)) => format!(
            "{}\n…[truncated; full file: {}]",
            &content[..cut],
            path.display()
        ),
        None => content.to_owned(),
    };
    Some(format!(
        "<{tag} path=\"{}\">\n{text}\n</{tag}>",
        escape_attr(path)
    ))
}

fn escape_attr(path: &Path) -> String {
    path.to_string_lossy()
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_files_add_nothing() {
        let config = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let block = system_block(config.path(), Some(workspace.path()));
        #[cfg(not(unix))]
        let block = system_block(config.path(), None);
        assert_eq!(block, "");
    }

    #[test]
    fn blank_files_add_nothing() {
        let config = tempfile::tempdir().unwrap();
        fs::write(config.path().join(AGENTS_FILE), " \n\t").unwrap();
        assert_eq!(system_block(config.path(), None), "");
    }

    #[cfg(unix)]
    #[test]
    fn global_instructions_come_before_workspace_instructions() {
        let config = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        fs::write(config.path().join(AGENTS_FILE), "global guidance\n").unwrap();
        fs::write(workspace.path().join(AGENTS_FILE), "workspace guidance\n").unwrap();

        let block = system_block(config.path(), Some(workspace.path()));
        let global = format!(
            "<user_instructions path=\"{}\">\nglobal guidance\n</user_instructions>",
            config.path().join(AGENTS_FILE).display()
        );
        let project = format!(
            "<project_instructions path=\"{}\">\nworkspace guidance\n</project_instructions>",
            workspace.path().join(AGENTS_FILE).display()
        );
        assert_eq!(block, format!("{global}\n\n{project}"));
    }

    #[cfg(unix)]
    #[test]
    fn workspace_symlinks_are_not_followed() {
        let config = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("AGENTS.md");
        fs::write(&secret, "outside guidance").unwrap();
        std::os::unix::fs::symlink(&secret, workspace.path().join(AGENTS_FILE)).unwrap();

        assert!(!system_block(config.path(), Some(workspace.path())).contains("outside guidance"));
    }

    #[test]
    fn truncation_is_marked_with_the_full_path() {
        let config = tempfile::tempdir().unwrap();
        let path = config.path().join(AGENTS_FILE);
        fs::write(&path, "é".repeat(MAX_CHARS + 5)).unwrap();

        let block = system_block(config.path(), None);
        let text = format!(
            "{}\n…[truncated; full file: {}]",
            "é".repeat(MAX_CHARS),
            path.display()
        );
        assert!(block.contains(&text), "{block}");
        assert!(!block.contains(&"é".repeat(MAX_CHARS + 1)));
    }
}
