//! Skills: folders of instructions the model can load by name.
//!
//! A skill is a directory holding a `SKILL.md` file whose optional frontmatter
//! carries a `name` and `description`. User skills live in
//! `<config_dir>/skills`; workspace skills live in `.agents/skills` and
//! `.skills` at the workspace root. Later roots win when names collide, so a
//! workspace overrides the user's skills and `.skills` overrides
//! `.agents/skills`.
//!
//! A thread discovers its skills when it opens. The model only sees names and
//! descriptions, inside the `skill` tool's description, and asks for a skill's
//! body or a file in that skill's folder by name. The tool is read-only and
//! needs no approval: everything it returns is fixed when the workspace is
//! bound, and reads stay inside the chosen skill's folder.

use std::{
    collections::BTreeMap,
    fs,
    path::{Component, Path, PathBuf},
};

use async_trait::async_trait;
use celeste_core::{Tool, ToolContext, ToolError, ToolOutput, ToolSpec, Toolbox};
use celeste_tools::Workspace;
use serde::Deserialize;
use serde_json::{Value, json};

const SKILL_FILE: &str = "SKILL.md";
const WORKSPACE_SKILL_DIRS: [&str; 2] = [".agents/skills", ".skills"];
const MAX_DESCRIPTION_CHARS: usize = 1024;
const MAX_FILE_BYTES: usize = 1024 * 1024;
const MAX_FILES_LISTED: usize = 100;
const MAX_ENTRIES_VISITED: usize = 2000;

/// Add a `skill` tool for the skills found in the config directory and
/// workspace. Leaves the toolbox unchanged when there are no skills.
pub(crate) fn register(
    config_dir: &Path,
    workspace: &Workspace,
    tools: &mut Toolbox,
) -> Result<(), ToolError> {
    let index = SkillIndex::discover(config_dir, workspace);
    if index.skills.is_empty() {
        return Ok(());
    }
    tools.insert(SkillTool {
        skills: index.skills,
    })
}

struct SkillIndex {
    skills: BTreeMap<String, Skill>,
}

impl SkillIndex {
    fn discover(config_dir: &Path, workspace: &Workspace) -> Self {
        let mut skills = BTreeMap::new();
        discover_user(&config_dir.join("skills"), &mut skills);
        for relative in WORKSPACE_SKILL_DIRS {
            discover_workspace(workspace, relative, &mut skills);
        }
        Self { skills }
    }
}

struct Skill {
    name: String,
    description: String,
    /// The folder as the model should see it: workspace-relative for workspace
    /// skills, absolute for user skills.
    location: String,
    body: String,
    /// The reader rooted at the workspace root for workspace skills, or at the
    /// skill's own folder for user skills.
    root: Workspace,
    /// The skill folder's path relative to `root`, empty for user skills.
    dir: String,
}

impl Skill {
    fn folder(&self) -> PathBuf {
        if self.dir.is_empty() {
            self.root.path().to_path_buf()
        } else {
            self.root.path().join(&self.dir)
        }
    }

    fn read(&self, file: &str) -> Result<String, ToolError> {
        let path = if self.dir.is_empty() {
            PathBuf::from(file)
        } else {
            Path::new(&self.dir).join(file)
        };
        let path = path
            .to_str()
            .ok_or_else(|| ToolError::invalid("file path is not valid UTF-8"))?;
        self.root.read(path)
    }
}

fn discover_user(root: &Path, skills: &mut BTreeMap<String, Skill>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let mut dirs: Vec<(String, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| Some((entry.file_name().into_string().ok()?, entry.path())))
        .collect();
    dirs.sort_by(|a, b| a.0.cmp(&b.0));
    for (dir_name, path) in dirs {
        let Ok(source) = Workspace::new(&path) else {
            continue;
        };
        let Ok(content) = source.read(SKILL_FILE) else {
            continue;
        };
        let location = source.path().display().to_string();
        if let Some(skill) = build_skill(&dir_name, content, source, String::new(), location) {
            skills.insert(skill.name.clone(), skill);
        }
    }
}

fn discover_workspace(workspace: &Workspace, relative: &str, skills: &mut BTreeMap<String, Skill>) {
    let Ok(entries) = fs::read_dir(workspace.path().join(relative)) else {
        return;
    };
    let mut dirs: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    dirs.sort();
    for dir_name in dirs {
        let dir = format!("{relative}/{dir_name}");
        let file = format!("{dir}/{SKILL_FILE}");
        let Ok(content) = workspace.read(&file) else {
            continue;
        };
        if let Some(skill) = build_skill(&dir_name, content, workspace.clone(), dir.clone(), dir) {
            skills.insert(skill.name.clone(), skill);
        }
    }
}

fn build_skill(
    dir_name: &str,
    content: String,
    root: Workspace,
    dir: String,
    location: String,
) -> Option<Skill> {
    let (meta, body) = split_frontmatter(content);
    let body = cap_text(body.trim().to_owned());
    if body.is_empty() {
        return None;
    }
    let name = meta
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(dir_name)
        .to_owned();
    let description: String = meta
        .description
        .as_deref()
        .unwrap_or("")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let description = description.chars().take(MAX_DESCRIPTION_CHARS).collect();
    Some(Skill {
        name,
        description,
        location,
        body,
        root,
        dir,
    })
}

#[derive(Default)]
struct FrontMatter {
    name: Option<String>,
    description: Option<String>,
}

/// Split optional `---` frontmatter from a skill body. Only the two fields a
/// skill needs are read: quoted single-line values and `>`/`|` blocks whose
/// continuation lines are indented. Everything else is ignored.
fn split_frontmatter(content: String) -> (FrontMatter, String) {
    let content = match content.strip_prefix('\u{feff}') {
        Some(rest) => rest.to_owned(),
        None => content,
    };
    let lines: Vec<&str> = content.lines().collect();
    if lines.first().is_none_or(|line| line.trim() != "---") {
        return (FrontMatter::default(), content);
    }
    let Some(end) = lines.iter().skip(1).position(|line| line.trim() == "---") else {
        return (FrontMatter::default(), content);
    };
    let end = end + 1;
    let mut meta = FrontMatter::default();
    let mut key: Option<&str> = None;
    for line in &lines[1..end] {
        if line.starts_with(' ') || line.starts_with('\t') {
            let value = line.trim();
            if value.is_empty() {
                continue;
            }
            match key {
                Some("name") => append(&mut meta.name, value),
                Some("description") => append(&mut meta.description, value),
                _ => {}
            }
            continue;
        }
        let Some((raw_key, raw_value)) = line.split_once(':') else {
            key = None;
            continue;
        };
        let name = raw_key.trim();
        if name.is_empty() || name.starts_with('#') {
            key = None;
            continue;
        }
        let value = raw_value.trim();
        let value = if matches!(value, ">" | "|" | ">-" | "|-" | ">+" | "|+") {
            ""
        } else {
            unquote(value)
        };
        match name {
            "name" => meta.name = Some(value.to_owned()),
            "description" => meta.description = Some(value.to_owned()),
            _ => {}
        }
        key = Some(name);
    }
    let body = lines[end + 1..].join("\n");
    (meta, body)
}

fn unquote(value: &str) -> &str {
    for quote in ['"', '\''] {
        if let Some(inner) = value
            .strip_prefix(quote)
            .and_then(|rest| rest.strip_suffix(quote))
        {
            return inner;
        }
    }
    value
}

fn append(field: &mut Option<String>, text: &str) {
    let slot = field.get_or_insert_with(String::new);
    if !slot.is_empty() {
        slot.push(' ');
    }
    slot.push_str(text);
}

fn cap_text(mut text: String) -> String {
    if text.len() <= MAX_FILE_BYTES {
        return text;
    }
    let cut = text.floor_char_boundary(MAX_FILE_BYTES);
    text.truncate(cut);
    text.push_str("\n[truncated]");
    text
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    name: String,
    #[serde(default)]
    file: Option<String>,
}

impl Args {
    fn parse(value: &Value) -> Result<Self, ToolError> {
        let args =
            Self::deserialize(value).map_err(|error| ToolError::invalid(error.to_string()))?;
        if let Some(file) = &args.file {
            validate_file(file)?;
        }
        Ok(args)
    }
}

fn validate_file(file: &str) -> Result<(), ToolError> {
    if file.is_empty() || file.contains('\0') || file.ends_with('/') {
        return Err(ToolError::invalid(
            "file must be a relative path to a file inside the skill's folder",
        ));
    }
    let path = Path::new(file);
    if path.is_absolute() {
        return Err(ToolError::invalid(
            "file must be relative to the skill's folder",
        ));
    }
    let mut named = false;
    for component in path.components() {
        match component {
            Component::Normal(_) => named = true,
            Component::CurDir => {}
            _ => {
                return Err(ToolError::invalid(
                    "file must stay inside the skill's folder",
                ));
            }
        }
    }
    if !named {
        return Err(ToolError::invalid(
            "file must name a file inside the skill's folder",
        ));
    }
    Ok(())
}

struct SkillTool {
    skills: BTreeMap<String, Skill>,
}

#[async_trait]
impl Tool for SkillTool {
    fn spec(&self) -> ToolSpec {
        let mut list = String::new();
        for skill in self.skills.values() {
            list.push_str("- ");
            list.push_str(&skill.name);
            if !skill.description.is_empty() {
                list.push_str(": ");
                list.push_str(&skill.description);
            }
            list.push('\n');
        }
        let description = format!(
            "Load a skill's instructions, or a file inside its folder. A skill is a folder of \
             instructions for a particular kind of task. When the current task matches a skill's \
             description, call this tool with the skill's name before starting the task. The \
             description only tells you when the skill applies; the SKILL.md body holds the \
             actual instructions and must be read first.\n\n<available_skills>\n{list}</available_skills>\n\n\
             Pass \"name\" to load the skill's SKILL.md. Pass \"file\" with a path relative to the \
             skill's folder to read another file in that folder, for example \
             \"references/checklist.md\"."
        );
        ToolSpec {
            name: "skill".into(),
            description,
            schema: json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Name of the skill to load"
                    },
                    "file": {
                        "type": "string",
                        "description": "Path of a file inside the skill's folder, relative to that folder. Omit to load SKILL.md."
                    }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
        }
    }

    async fn execute(&self, value: &Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args = Args::parse(value)?;
        let Some(skill) = self.skills.get(&args.name) else {
            let available: Vec<&str> = self.skills.keys().map(String::as_str).collect();
            return Err(ToolError::invalid(format!(
                "unknown skill {:?}; available skills: {}",
                args.name,
                available.join(", ")
            )));
        };
        if let Some(file) = &args.file {
            let content = cap_text(skill.read(file)?);
            let mut output = ToolOutput::text(format!(
                "Skill: {}\nLocation: {}\nFile: {}\n\n{content}",
                skill.name, skill.location, file
            ));
            output.annotation = Some(file.clone());
            return Ok(output);
        }
        let files = list_files(skill);
        let mut text = format!("Skill: {}\nLocation: {}\n", skill.name, skill.location);
        if !files.is_empty() {
            text.push_str("Files: ");
            text.push_str(&files.join(", "));
            text.push('\n');
        }
        text.push('\n');
        text.push_str(&skill.body);
        let mut output = ToolOutput::text(text);
        output.annotation = Some(skill.name.clone());
        Ok(output)
    }
}

fn list_files(skill: &Skill) -> Vec<String> {
    let mut files = Vec::new();
    let mut budget = MAX_ENTRIES_VISITED;
    collect_files(&skill.folder(), Path::new(""), &mut files, &mut budget);
    files.sort();
    files.truncate(MAX_FILES_LISTED);
    files
}

fn collect_files(folder: &Path, relative: &Path, files: &mut Vec<String>, budget: &mut usize) {
    if *budget == 0 || files.len() >= MAX_FILES_LISTED {
        return;
    }
    let Ok(entries) = fs::read_dir(folder.join(relative)) else {
        return;
    };
    let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        if *budget == 0 || files.len() >= MAX_FILES_LISTED {
            return;
        }
        *budget -= 1;
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = relative.join(entry.file_name());
        if kind.is_dir() {
            collect_files(folder, &path, files, budget);
        } else if kind.is_file()
            && path != Path::new(SKILL_FILE)
            && let Some(path) = path.to_str()
        {
            files.push(path.to_owned());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn write_skill(root: &Path, relative: &str, text: &str) {
        let dir = root.join(relative);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(SKILL_FILE), text).unwrap();
    }

    fn tool(config_dir: &Path, workspace_root: &Path) -> SkillTool {
        let workspace = Workspace::new(workspace_root).unwrap();
        SkillTool {
            skills: SkillIndex::discover(config_dir, &workspace).skills,
        }
    }

    #[test]
    fn frontmatter_is_optional_and_tolerant() {
        let (meta, body) =
            split_frontmatter("---\nname: release\ndescription: Cut a release\n---\nBody".into());
        assert_eq!(meta.name.as_deref(), Some("release"));
        assert_eq!(meta.description.as_deref(), Some("Cut a release"));
        assert_eq!(body, "Body");

        let (meta, body) = split_frontmatter("No frontmatter here".into());
        assert!(meta.name.is_none() && meta.description.is_none());
        assert_eq!(body, "No frontmatter here");

        let (meta, body) =
            split_frontmatter("---\nname: \"quoted\"\ndescription: 'single'\n---\nBody".into());
        assert_eq!(meta.name.as_deref(), Some("quoted"));
        assert_eq!(meta.description.as_deref(), Some("single"));
        assert_eq!(body, "Body");

        let (meta, body) = split_frontmatter(
            "---\nname: block\ndescription: >\n  first line\n  second line\n---\n## Steps\n---\nMore"
                .into(),
        );
        assert_eq!(meta.name.as_deref(), Some("block"));
        assert_eq!(meta.description.as_deref(), Some("first line second line"));
        assert_eq!(body, "## Steps\n---\nMore");

        let (meta, body) = split_frontmatter("---\nname: unclosed\nBody".into());
        assert!(meta.name.is_none());
        assert_eq!(body, "---\nname: unclosed\nBody");

        let (meta, body) = split_frontmatter("\u{feff}---\nname: bom\n---\nBody".into());
        assert_eq!(meta.name.as_deref(), Some("bom"));
        assert_eq!(body, "Body");
    }

    #[test]
    fn discovery_merges_roots_with_later_ones_winning() {
        let config = tempdir().unwrap();
        let project = tempdir().unwrap();
        write_skill(
            config.path(),
            "skills/global",
            "---\nname: global\ndescription: user skill\n---\nuser body",
        );
        write_skill(
            config.path(),
            "skills/shared",
            "---\nname: shared\ndescription: user shared\n---\nuser shared body",
        );
        write_skill(
            project.path(),
            ".agents/skills/agent",
            "---\nname: agent\ndescription: agent skill\n---\nagent body",
        );
        write_skill(
            project.path(),
            ".skills/shared",
            "---\nname: shared\ndescription: workspace shared\n---\nworkspace shared body",
        );
        write_skill(
            project.path(),
            ".skills/empty",
            "---\nname: empty\ndescription: nothing\n---\n   ",
        );
        let broken = project.path().join(".skills/broken");
        fs::create_dir_all(&broken).unwrap();
        fs::write(broken.join(SKILL_FILE), [0xff, 0xfe]).unwrap();
        fs::create_dir_all(project.path().join(".skills/no-file")).unwrap();

        let tool = tool(config.path(), project.path());
        let names: Vec<&str> = tool.skills.keys().map(String::as_str).collect();
        assert_eq!(names, ["agent", "global", "shared"]);
        assert_eq!(tool.skills["shared"].description, "workspace shared");
        assert_eq!(tool.skills["shared"].body, "workspace shared body");
        assert_eq!(tool.skills["shared"].location, ".skills/shared");
        assert_eq!(tool.skills["agent"].location, ".agents/skills/agent");
        assert!(tool.skills["global"].location.ends_with("skills/global"));
    }

    #[test]
    fn workspace_discovery_is_per_workspace() {
        let config = tempdir().unwrap();
        let first = tempdir().unwrap();
        let second = tempdir().unwrap();
        write_skill(
            config.path(),
            "skills/global",
            "---\ndescription: every workspace\n---\nglobal body",
        );
        write_skill(
            first.path(),
            ".skills/one",
            "---\ndescription: first\n---\nfirst body",
        );
        write_skill(
            second.path(),
            ".skills/two",
            "---\ndescription: second\n---\nsecond body",
        );

        let one = tool(config.path(), first.path());
        let two = tool(config.path(), second.path());
        assert_eq!(
            one.skills.keys().map(String::as_str).collect::<Vec<_>>(),
            ["global", "one"]
        );
        assert_eq!(
            two.skills.keys().map(String::as_str).collect::<Vec<_>>(),
            ["global", "two"]
        );
    }

    #[test]
    fn name_falls_back_to_the_directory_and_description_is_shortened() {
        let config = tempdir().unwrap();
        let project = tempdir().unwrap();
        let long = "word ".repeat(400);
        write_skill(
            config.path(),
            "skills/release",
            &format!("---\ndescription: >\n  {long}\n---\nBody"),
        );
        write_skill(
            project.path(),
            ".skills/no-frontmatter",
            "Just instructions",
        );

        let tool = tool(config.path(), project.path());
        assert_eq!(tool.skills["release"].name, "release");
        assert_eq!(
            tool.skills["release"].description.chars().count(),
            MAX_DESCRIPTION_CHARS
        );
        assert!(tool.skills["release"].description.starts_with("word word"));
        assert_eq!(tool.skills["no-frontmatter"].body, "Just instructions");
        assert_eq!(tool.skills["no-frontmatter"].description, "");
    }

    #[test]
    fn the_spec_lists_skills_sorted_and_the_body_lists_folder_files() {
        let config = tempdir().unwrap();
        let project = tempdir().unwrap();
        write_skill(
            config.path(),
            "skills/release",
            "---\nname: release\ndescription: Cut a release\n---\n## Steps\n1. Tag it.",
        );
        let folder = config.path().join("skills/release");
        fs::create_dir_all(folder.join("references")).unwrap();
        fs::create_dir_all(folder.join("scripts")).unwrap();
        fs::write(folder.join("references/checklist.md"), "checklist").unwrap();
        fs::write(folder.join("scripts/tag.sh"), "#!/bin/sh\n").unwrap();

        let tool = tool(config.path(), project.path());
        let spec = tool.spec();
        assert_eq!(spec.name, "skill");
        assert!(spec.description.contains("- release: Cut a release\n"));
        assert!(spec.description.contains("<available_skills>"));

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let output = runtime
            .block_on(tool.execute(&json!({"name": "release"}), &ToolContext::default()))
            .unwrap();
        assert!(output.text.contains("Skill: release\n"));
        assert!(
            output
                .text
                .contains("Files: references/checklist.md, scripts/tag.sh\n")
        );
        assert!(output.text.ends_with("## Steps\n1. Tag it."));
        assert!(!output.text.contains("Files: SKILL.md"));

        let file = runtime
            .block_on(tool.execute(
                &json!({"name": "release", "file": "./references/checklist.md"}),
                &ToolContext::default(),
            ))
            .unwrap();
        assert!(file.text.ends_with("\n\nchecklist"));
        assert!(file.text.contains("File: ./references/checklist.md"));
    }

    #[test]
    fn the_tool_rejects_unknown_names_and_paths_outside_the_folder() {
        let config = tempdir().unwrap();
        let project = tempdir().unwrap();
        write_skill(
            config.path(),
            "skills/release",
            "---\nname: release\ndescription: Cut a release\n---\nBody",
        );
        fs::write(config.path().join("secret"), "do not read").unwrap();

        let tool = tool(config.path(), project.path());
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let run = |args: Value| runtime.block_on(tool.execute(&args, &ToolContext::default()));

        let unknown = run(json!({"name": "missing"})).unwrap_err();
        assert!(matches!(unknown, ToolError::InvalidArguments(_)));
        let message = unknown.to_string();
        assert!(message.contains("unknown skill") && message.contains("release"));

        for file in [
            "../secret",
            "../../secret",
            "/etc/hosts",
            "references/../../secret",
            "",
            ".",
        ] {
            let error = run(json!({"name": "release", "file": file})).unwrap_err();
            assert!(
                matches!(error, ToolError::InvalidArguments(_)),
                "{file:?} should be invalid, got {error:?}"
            );
        }
        let missing = run(json!({"name": "release", "file": "missing.md"})).unwrap_err();
        assert!(matches!(missing, ToolError::Failed { .. }));
        let directory = run(json!({"name": "release", "file": "references"})).unwrap_err();
        assert!(matches!(directory, ToolError::Failed { .. }));
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_files_inside_a_skill_folder_are_not_read() {
        use std::os::unix::fs::symlink;

        let config = tempdir().unwrap();
        let project = tempdir().unwrap();
        write_skill(
            config.path(),
            "skills/release",
            "---\nname: release\ndescription: Cut a release\n---\nBody",
        );
        let outside = project.path().join("outside.txt");
        fs::write(&outside, "outside").unwrap();
        symlink(&outside, config.path().join("skills/release/link.md")).unwrap();

        let tool = tool(config.path(), project.path());
        let runtime = tokio::runtime::Runtime::new().unwrap();
        assert!(
            runtime
                .block_on(tool.execute(
                    &json!({"name": "release", "file": "link.md"}),
                    &ToolContext::default()
                ))
                .is_err()
        );
        let listed = runtime
            .block_on(tool.execute(&json!({"name": "release"}), &ToolContext::default()))
            .unwrap();
        assert!(!listed.text.contains("link.md"));
    }

    #[cfg(unix)]
    #[test]
    fn workspace_skills_cannot_escape_through_symlinks() {
        use std::os::unix::fs::symlink;

        let config = tempdir().unwrap();
        let project = tempdir().unwrap();
        let elsewhere = tempdir().unwrap();
        fs::create_dir_all(elsewhere.path().join("skill")).unwrap();
        fs::write(
            elsewhere.path().join("skill/SKILL.md"),
            "---\nname: escaped\ndescription: outside\n---\noutside body",
        )
        .unwrap();
        fs::create_dir_all(project.path().join(".skills")).unwrap();
        symlink(
            elsewhere.path().join("skill"),
            project.path().join(".skills/escaped"),
        )
        .unwrap();
        write_skill(
            project.path(),
            ".skills/real",
            "---\ndescription: inside\n---\ninside body",
        );
        let outside = elsewhere.path().join("secret");
        fs::write(&outside, "secret").unwrap();
        symlink(&outside, project.path().join(".skills/real/secret.md")).unwrap();

        let tool = tool(config.path(), project.path());
        assert_eq!(
            tool.skills.keys().map(String::as_str).collect::<Vec<_>>(),
            ["real"]
        );
        let runtime = tokio::runtime::Runtime::new().unwrap();
        assert!(
            runtime
                .block_on(tool.execute(
                    &json!({"name": "real", "file": "secret.md"}),
                    &ToolContext::default()
                ))
                .is_err()
        );
    }
}
