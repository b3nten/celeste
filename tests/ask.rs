use celeste_core::{Delta, Message, Script, ScriptedModel, Usage};
use celeste_server::Server;
use std::{fs, process::Stdio, sync::Arc};
use tokio::{io::AsyncWriteExt, process::Command};

#[tokio::test]
async fn piped_ask_requires_configuration_and_only_writes_the_final_answer() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("celeste");
    let workspace = tempfile::tempdir().unwrap();
    let command = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_celeste"));
        cmd.env("XDG_CONFIG_HOME", root.path())
            .current_dir(workspace.path())
            .arg("ask")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    };
    let output = command().arg("hello").output().await.unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("celeste ask --configure"));

    let model = Arc::new(ScriptedModel::new(vec![Script {
        deltas: vec![Delta::reasoning("private"), Delta::text("draft")],
        message: Some(Message::assistant("final\n").with_usage(Usage {
            input_tokens: 42,
            ..Default::default()
        })),
        hangs: false,
    }]));
    let resolver = model.clone();
    let listener = Server::load_or_init_in(&dir)
        .unwrap()
        .with_resolver(move |_, _| Ok(resolver.clone()))
        .with_configured_workspace()
        .unwrap()
        .bind()
        .await
        .unwrap();
    let task = tokio::spawn(listener.serve());
    fs::write(
        dir.join("ask.ron"),
        r#"(provider: "mock", model: "test", reasoning: None)"#,
    )
    .unwrap();
    let mut child = command()
        .arg("summarize")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"one\ntwo\n")
        .await
        .unwrap();
    let output = child.wait_with_output().await.unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"final\n");
    assert!(output.stderr.is_empty());
    let requests = model.requests();
    assert_eq!(
        requests[0].messages.last().unwrap().text(),
        "summarize\n\none\ntwo"
    );
    task.abort();
}
