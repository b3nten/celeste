#![cfg(unix)]

use celeste_core::{ToolCall, ToolContext, ToolExecutor, ToolStatus};
use celeste_tools::{Workspace, coding, file_scope, files, scoped_coding, scoped_files};
use serde_json::json;
use std::fs;

#[tokio::test]
async fn file_tools_share_the_workspace_without_granting_a_shell() {
    let dir = tempfile::tempdir().unwrap();
    let tools = files(Workspace::new(dir.path()).unwrap()).unwrap();
    let context = ToolContext::default();
    let calls = [
        ToolCall::new("1", "write", json!({"path":"notes", "content":"first"})),
        ToolCall::new(
            "2",
            "edit",
            json!({
                "path":"notes",
                "edits":[{"old_string":"first", "new_string":"second"}]
            }),
        ),
        ToolCall::new("3", "read", json!(r#"{"path":"notes"}"#)),
    ];
    for call in calls {
        let result = tools.execute(&call, &context).await;
        assert_eq!(result.id, call.id);
        assert_eq!(result.status, ToolStatus::Ok, "{}", result.text());
        if call.name == "read" {
            assert!(result.text().contains("second"));
        }
    }
    let shell = ToolCall::new("4", "bash", json!({"command":"true"}));
    assert!(tools.execute(&shell, &context).await.is_error());
}

#[tokio::test]
async fn file_tools_deny_linked_targets_even_without_an_application_policy() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    fs::create_dir(&root).unwrap();
    let outside = dir.path().join("outside");
    fs::write(&outside, "original").unwrap();
    std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
    let tools = files(Workspace::new(root).unwrap()).unwrap();
    let context = ToolContext::default();
    for call in [
        ToolCall::new("1", "read", json!({"path":"link"})),
        ToolCall::new("2", "write", json!({"path":"link", "content":"new"})),
        ToolCall::new(
            "3",
            "edit",
            json!({
                "path":"link",
                "edits":[{"old_string":"original", "new_string":"new"}]
            }),
        ),
    ] {
        let result = tools.execute(&call, &context).await;
        assert!(result.is_denied(), "{result:?}");
    }
    assert_eq!(fs::read_to_string(outside).unwrap(), "original");
}

#[tokio::test]
async fn scoped_tools_enforce_both_sides_of_the_boundary_on_every_call() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().canonicalize().unwrap();
    let root = parent.join("project");
    fs::create_dir(&root).unwrap();
    let workspace = Workspace::new(&root).unwrap();
    let internal = scoped_files(workspace.clone(), false).unwrap();
    let external = scoped_files(workspace.clone(), true).unwrap();
    let standalone = files(workspace.clone()).unwrap();
    let ctx = ToolContext::default();
    for (relative, target, allowed, denied) in [
        (
            "../project/sub/../notes",
            root.join("notes"),
            &internal,
            &external,
        ),
        (
            "../project-other/./deep/notes",
            parent.join("project-other/deep/notes"),
            &external,
            &internal,
        ),
    ] {
        let expected = (!target.starts_with(&root)).then(|| target.clone());
        for path in [relative, target.to_str().unwrap()] {
            assert_eq!(file_scope(&workspace, path).unwrap(), expected);
        }
        let write = ToolCall::new(
            "1",
            "write",
            json!({"file_path":relative, "content":"first"}),
        );
        let edit = ToolCall::new(
            "2",
            "edit",
            json!({"path":target, "start":1, "new_string":"second"}),
        );
        let read = ToolCall::new("3", "read", json!({"path":target}));
        for tools in [denied, &standalone] {
            for call in [&write, &edit, &read] {
                let result = tools.execute(call, &ctx).await;
                assert!(result.is_denied(), "{result:?}");
            }
        }
        assert!(!target.exists());
        assert!(!root.join("sub").exists());
        if expected.is_some() {
            assert!(!target.parent().unwrap().exists());
        }
        for call in [&write, &edit] {
            let result = allowed.execute(call, &ctx).await;
            assert_eq!(result.status, ToolStatus::Ok, "{result:?}");
            assert_eq!(result.output.written, std::slice::from_ref(&target));
            if call.name == "edit" {
                assert_eq!(result.output.diff.unwrap().path, target);
            }
        }
        assert!(allowed.execute(&read, &ctx).await.text().contains("second"));
        assert!(denied.execute(&read, &ctx).await.is_denied());
        assert!(denied.execute(&write, &ctx).await.is_denied());
        assert_eq!(fs::read_to_string(target).unwrap(), "second");
    }
    for invalid in ["", ".", "..", "/", "a/", "a/.", "a/..", "../a\0"] {
        assert!(file_scope(&workspace, invalid).is_err());
    }
}

#[tokio::test]
async fn external_files_refuse_links_even_when_swapped_in_after_classification() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    fs::create_dir(&root).unwrap();
    let workspace = Workspace::new(&root).unwrap();
    let external = scoped_files(workspace.clone(), true).unwrap();
    let ctx = ToolContext::default();
    let target = root.join("original");
    fs::write(&target, "first").unwrap();
    for relative in ["../link/original", "../leaf", "../hard"] {
        let path = file_scope(&workspace, relative).unwrap().unwrap();
        match relative {
            "../link/original" => {
                std::os::unix::fs::symlink(&root, path.parent().unwrap()).unwrap()
            }
            "../leaf" => std::os::unix::fs::symlink(&target, &path).unwrap(),
            _ => fs::hard_link(&target, &path).unwrap(),
        }
        for call in [
            ToolCall::new("1", "read", json!({"path":path})),
            ToolCall::new("2", "write", json!({"path":path, "content":"bad"})),
            ToolCall::new(
                "3",
                "edit",
                json!({"path":path, "start":1, "new_string":"bad"}),
            ),
        ] {
            let result = external.execute(&call, &ctx).await;
            assert!(result.is_denied(), "{result:?}");
        }
    }
    assert_eq!(fs::read_to_string(target).unwrap(), "first");
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn scoped_coding_advertises_approval_but_never_grants_external_access() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(dir.path()).unwrap();
    let tools = scoped_coding(workspace.clone()).unwrap();
    let standalone = coding(workspace).unwrap();
    let specs = tools.specs();
    let ordinary = standalone.specs();
    assert_eq!(specs.len(), 4);
    for (spec, plain) in specs.iter().zip(ordinary) {
        if spec.name == "bash" {
            assert_eq!(spec, &plain);
        } else {
            let description = &spec.schema["properties"]["path"]["description"];
            assert!(description.as_str().unwrap().contains("requires approval"));
            assert!(!plain.schema.to_string().contains("approval"));
        }
    }
    let call = ToolCall::new("1", "read", json!({"path":"../other"}));
    assert!(
        tools
            .execute(&call, &ToolContext::default())
            .await
            .is_denied()
    );
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn coding_exposes_four_tools_and_no_escalation_switch() {
    let dir = tempfile::tempdir().unwrap();
    let tools = coding(Workspace::new(dir.path()).unwrap()).unwrap();
    let specs = tools.specs();
    let names: Vec<_> = specs.iter().map(|spec| spec.name.as_str()).collect();
    assert_eq!(names, ["read", "write", "edit", "bash"]);
    for spec in specs {
        assert_eq!(spec.schema["additionalProperties"], false);
        assert!(spec.schema["properties"].get("sandbox").is_none());
    }
    let call = ToolCall::new("1", "bash", json!({"sandbox":false, "command":"true"}));
    let ctx = ToolContext::default();
    assert_eq!(
        tools.execute(&call, &ctx).await.status,
        ToolStatus::InvalidArguments
    );
    ctx.cancel.cancel();
    let call = ToolCall::new("2", "bash", json!({"command":"true"}));
    assert!(tools.execute(&call, &ctx).await.is_cancelled());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn bash_reports_output_status_and_truncation_through_the_core_executor() {
    let dir = tempfile::tempdir().unwrap();
    let tools = coding(Workspace::new(dir.path()).unwrap()).unwrap();
    let call = ToolCall::new(
        "1",
        "bash",
        json!({
            "command": "printf abcdef; exit 7",
            "max_output_bytes": 4
        }),
    );
    let result = tools.execute(&call, &ToolContext::default()).await;
    assert_eq!(result.output.exit_code, Some(7), "{result:?}");
    assert!(result.text().contains("[exit code 7]"));
    assert!(result.output.truncated.is_some());
    assert!(!result.text().contains("abcdef"));
}

#[test]
fn coding_never_reopens_a_replaced_root_as_a_new_capability() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    fs::create_dir(&root).unwrap();
    let workspace = Workspace::new(&root).unwrap();
    fs::rename(&root, dir.path().join("moved")).unwrap();
    fs::create_dir(root).unwrap();
    assert!(scoped_coding(workspace.clone()).is_err());
    assert!(coding(workspace).is_err());
}
