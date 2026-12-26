use super::*;
use crate::app::Notice;
use celeste_client::{
    Approval, CompactionId, CompactionOutcome, Endpoint, Event as AgentEvent, EventKind, History,
    HistoryItem, IdleReason, PendingKind, ReviewDecision, ReviewEvent, ServerEvent,
    ServerExtension, ServerItem, SessionInfo, StatusId, StatusRecord, ThreadId, WorkspaceInfo,
};
use celeste_core::{Delta, Message, Reasoning, ToolCall, ToolOutput, ToolResult, Usage};
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::backend::TestBackend;
use serde_json::json;

fn fixture() -> App {
    App::new(
        Client::new(Endpoint {
            port: 0,
            token: String::new(),
        }),
        SessionOptions::new("provider", "model"),
        WorkspaceInfo {
            id: 1,
            name: "Default".into(),
            directory: Some("/project".into()),
        },
    )
}

fn start_chat(app: &mut App) {
    app.session = Some(SessionInfo {
        id: 1,
        workspace_id: app.workspace.id,
        main_thread_id: None,
        title: "Chat".into(),
        auto_approve: false,
    });
}

fn message(app: &App) -> String {
    app.input.message(&crate::commands::chat::COMMANDS).text()
}

async fn finish_paste(app: &mut App) {
    let result = app.loading.as_mut().unwrap().await;
    app.finish_load(result);
}

#[tokio::test]
async fn drops_add_local_images_in_order_and_preserve_draft_on_failure() {
    use celeste_core::Part;
    let mut app = fixture();
    start_chat(&mut app);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a picture.png");
    let png = celeste_media::image::from_rgba("a.png", 1, 1, vec![255; 4]).unwrap();
    std::fs::write(&path, &png.data).unwrap();
    type_text(&mut app, "compare ").await;
    app.handle(Event::Paste(format!("'{}'", path.display())))
        .await
        .unwrap();
    finish_paste(&mut app).await;
    type_text(&mut app, " with ").await;
    app.handle(Event::Paste(format!("'{}' ", path.display())))
        .await
        .unwrap();
    finish_paste(&mut app).await;
    let draft = app.input.message(&crate::commands::chat::COMMANDS);
    assert!(
        matches!(draft.parts.as_slice(), [Part::Text { text }, Part::Attachment(a), Part::Text { text: middle }, Part::Attachment(b)] if text == "compare " && middle == " with " && a == b && a.data == png.data)
    );
    assert!(render(&mut app, 100, 20).contains("a picture.png"));
    std::fs::write(&path, b"invalid image").unwrap();
    app.handle(Event::Paste(format!("'{}'", path.display())))
        .await
        .unwrap();
    finish_paste(&mut app).await;
    assert!(matches!(app.notice, Some(Notice::Error(_))));
    assert_eq!(app.input.message(&crate::commands::chat::COMMANDS), draft);
    assert_eq!(app.input.attachments().count(), 2);
}

fn render(app: &mut App, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let buffer = terminal.backend().buffer();
    (0..height)
        .map(|y| {
            (0..width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Trimmed text inside a dialog's vertical borders, if the row is part of one.
fn dialog_row(row: &str) -> Option<&str> {
    let start = row.find('│')? + '│'.len_utf8();
    let end = row.rfind('│')?;
    (start < end).then(|| row[start..end].trim())
}

/// True when the composer's leading glyph is a spinner frame instead of the prompt.
fn spinning(screen: &str) -> bool {
    screen
        .lines()
        .last()
        .is_some_and(|line| view::SPINNER.iter().any(|frame| line.starts_with(frame)))
}

fn click(screen: &str, label: &str) -> Event {
    mouse_at(screen, label, MouseEventKind::Down(MouseButton::Left))
}

fn mouse_at(screen: &str, label: &str, kind: MouseEventKind) -> Event {
    use unicode_width::UnicodeWidthStr;
    let (row, line) = screen
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains(label))
        .unwrap();
    let prefix = line.split_once(label).unwrap().0;
    Event::Mouse(MouseEvent {
        kind,
        column: prefix.width() as u16,
        row: row as u16,
        modifiers: KeyModifiers::NONE,
    })
}

fn key(code: KeyCode) -> Event {
    Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

async fn type_text(app: &mut App, text: &str) {
    for c in text.chars() {
        app.handle(key(KeyCode::Char(c))).await.unwrap();
    }
}

#[tokio::test]
async fn provider_add_by_name_masks_credentials_and_preserves_the_draft() {
    let mut app = fixture();
    start_chat(&mut app);
    enter(&mut app, "unsent /provider add mistral").await;
    assert!(app.menus.is_empty());
    assert_eq!(message(&app), "unsent ");
    assert!(render(&mut app, 90, 20).contains("mistral · API key"));
    assert!(app.handle(key(KeyCode::Enter)).await.is_err());
    assert!(
        app.handle(Event::Paste("line\nbreak".into()))
            .await
            .is_err()
    );
    type_text(&mut app, "secret").await;
    app.handle(Event::Paste("-key\n".into())).await.unwrap();
    let screen = render(&mut app, 90, 20);
    assert!(!screen.contains("secret"));
    assert!(screen.contains("••••••••••"));
    app.handle(key(KeyCode::Esc)).await.unwrap();
    assert!(app.registration.is_none());
    assert_eq!(message(&app), "unsent ");
    assert!(app.transcript.is_empty());
    app.handle(ctrl('z')).await.unwrap();
    assert!(!message(&app).contains("secret"));
}

#[tokio::test]
async fn provider_picker_and_direct_sign_in_work_from_the_session_list() {
    let mut app = fixture();
    enter(&mut app, "/provider add").await;
    let menu = app.menus.last().unwrap();
    let names: Vec<_> = menu
        .choices
        .iter()
        .map(|choice| choice.label.as_str())
        .collect();
    assert_eq!(
        names,
        celeste_client::ProviderId::ALL.map(celeste_client::ProviderId::id)
    );
    enter(&mut app, "fireworks").await;
    assert!(render(&mut app, 90, 20).contains("fireworks-ai · API key"));
    app.handle(ctrl('c')).await.unwrap();
    enter(&mut app, "/provider add codex").await;
    let screen = render(&mut app, 90, 20);
    assert!(screen.contains("Continue in your browser"));
    app.handle(key(KeyCode::Esc)).await.unwrap();
    enter(&mut app, "/provider add codex --catalog-only").await;
    assert!(render(&mut app, 90, 20).contains("Registering provider"));
    assert!(app.on_list());
}

#[tokio::test]
async fn provider_add_rejects_unknown_ids_and_inline_secrets_locally() {
    for command in [
        "/provider add unsupported",
        "/provider add mistral secret",
        "/provider add unsupported --catalog-only",
    ] {
        let mut app = fixture();
        start_chat(&mut app);
        type_text(&mut app, command).await;
        let err = app.handle(key(KeyCode::Enter)).await.unwrap_err();
        assert!(!err.to_string().contains("secret"));
        assert!(app.registration.is_none());
        assert!(app.transcript.is_empty());
    }
}

#[tokio::test]
async fn provider_submission_keeps_chat_settings_and_displays_the_result() {
    let mut app = fixture();
    start_chat(&mut app);
    enter(&mut app, "/provider add openai").await;
    enter(&mut app, "test-secret").await;
    assert!(render(&mut app, 90, 20).contains("Registering provider"));
    app.registration_result(Ok(Some(celeste_client::ProviderInfo {
        id: "openai".into(),
        models: vec!["test".into()],
        details: Default::default(),
    })));
    let screen = render(&mut app, 90, 20);
    assert!(screen.contains("openai registered"));
    assert!(!screen.contains("test-secret"));
    assert!(app.registration.is_none());
    assert_eq!(app.options.provider, "provider");
    assert!(message(&app).is_empty());
}

#[tokio::test]
async fn slash_in_the_middle_preserves_the_draft_and_changes_reasoning() {
    let dir = tempfile::tempdir().unwrap();
    let (client, _server) = scripted_server(&dir, vec![]).await;
    let mut app = App::new(client, fixture().options, fixture().workspace);
    start_chat(&mut app);
    type_text(&mut app, "check /mo").await;
    let suggestions = render(&mut app, 80, 24);
    assert!(suggestions.contains("/model"));
    assert!(!suggestions.contains('╭'));
    app.handle(key(KeyCode::Enter)).await.unwrap();
    let picker = render(&mut app, 80, 24);
    assert!(picker.contains("✦ Model") && picker.contains("← default →"));
    assert!(picker.lines().last().unwrap().starts_with("› check "));
    assert_eq!(app.menu_area.x * 2 + app.menu_area.width, 80);
    // Centred in the space above the composer and the notice row.
    assert!((app.menu_area.y * 2 + app.menu_area.height).abs_diff(22) <= 1);
    app.handle(key(KeyCode::Right)).await.unwrap();
    app.handle(key(KeyCode::Right)).await.unwrap();
    app.handle(key(KeyCode::Enter)).await.unwrap();
    assert_eq!(app.options.reasoning, Some(Reasoning::Low));
    assert_eq!(app.input.take(), "check ");
}

async fn scripted_server(
    dir: &tempfile::TempDir,
    scripts: Vec<celeste_core::Script>,
) -> (Client, tokio::task::JoinHandle<celeste_server::Result<()>>) {
    let listener = celeste_server::Server::load_or_init_in(dir.path())
        .unwrap()
        .with_resolver(move |provider, name| {
            if name == "missing" {
                return Err(celeste_core::ModelError::BadModel {
                    model: name.into(),
                    message: format!("not registered for {provider}"),
                });
            }
            Ok(std::sync::Arc::new(celeste_core::ScriptedModel::named(
                name,
                scripts.clone(),
            )))
        })
        .bind()
        .await
        .unwrap();
    let client = Client::new(listener.endpoint().clone());
    (client, tokio::spawn(listener.serve()))
}

mod pick;
mod theme_picker;
mod workers;
#[tokio::test]
async fn title_renames_only_the_active_thread_without_sending_a_message() {
    let dir = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let (client, server) = scripted_server(&dir, vec![]).await;
    let workspace = client.create_workspace(project.path()).await.unwrap();
    let mut app = App::new(client.clone(), fixture().options, workspace);
    enter(&mut app, "/new Project notes").await;
    let session = app.session.as_ref().unwrap();
    assert_eq!(session.workspace_id, app.workspace.id);
    assert_eq!(session.title, "Project notes");
    let id = session.id;
    assert_eq!(client.threads(id).await.unwrap()[0].title, "Project notes");
    type_text(&mut app, "/title   ").await;
    let error = app.handle(key(KeyCode::Enter)).await.unwrap_err();
    assert!(error.to_string().contains("/title <text>"));
    assert!(app.prompt.is_none());
    assert_eq!(message(&app), "/title   ");
    enter(&mut app, "My title here  ").await;
    assert_eq!(app.session.as_ref().unwrap().title, "My title here");
    assert!(render(&mut app, 96, 24).starts_with("✦ Celeste ⋆ My title here"));
    assert!(app.input.is_empty());
    let main = app.thread.unwrap();
    assert_eq!(app.session.as_ref().unwrap().main_thread_id, Some(main));
    assert_eq!(client.threads(id).await.unwrap()[0].title, "My title here");

    enter(&mut app, "/threads").await;
    app.handle(key(KeyCode::Enter)).await.unwrap();
    let thread = app.thread.unwrap();
    assert_ne!(main, thread);
    assert_eq!(app.current_thread().unwrap().id, thread);
    assert!(!render(&mut app, 96, 24).starts_with("✦ Celeste ⋆ My title here"));
    type_text(&mut app, "draft /title Résumé /quit").await;
    assert!(app.prompt.is_none() && app.menus.is_empty());
    assert_eq!(message(&app), "draft /title Résumé /quit");
    app.handle(key(KeyCode::Enter)).await.unwrap();
    assert!(!app.quit);
    assert_eq!(app.thread, Some(thread));
    assert!(render(&mut app, 96, 24).starts_with("✦ Celeste ⋆ Résumé /quit"));
    let event = next_event(&mut app).await;
    assert!(
        matches!(&event, ServerEvent::ThreadUpdated(t) if t.id == thread && t.title == "Résumé /quit")
    );
    app.receive(event);
    assert!(app.transcript.is_empty());
    assert_eq!(app.input.take(), "draft ");
    assert_eq!(app.session.as_ref().unwrap().title, "My title here");
    app.reconnect(client.clone()).await.unwrap();
    assert!(render(&mut app, 96, 24).starts_with("✦ Celeste ⋆ Résumé /quit"));
    enter(&mut app, "/back").await;
    let list = render(&mut app, 96, 24);
    assert!(list.contains("My title here") && !list.contains("Résumé /quit"));
    client.promote_thread(thread).await.unwrap();
    app.handle(key(KeyCode::Enter)).await.unwrap();
    assert_eq!(app.thread, Some(thread));
    assert!(render(&mut app, 96, 24).starts_with("✦ Celeste ⋆ Résumé /quit"));
    server.abort();
}

async fn next_event(app: &mut App) -> ServerEvent {
    tokio::time::timeout(
        Duration::from_secs(5),
        app.live.as_mut().unwrap().next_event(),
    )
    .await
    .unwrap()
    .unwrap()
}

async fn until_idle(app: &mut App) {
    loop {
        let event = next_event(app).await;
        let idle =
            matches!(&event, ServerEvent::Agent(e) if matches!(e.kind, EventKind::Idle { .. }));
        app.receive(event);
        if idle {
            break;
        }
    }
}

#[tokio::test]
async fn dump_saves_current_thread_history_inside_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let (client, server) =
        scripted_server(&dir, vec![celeste_core::Script::says("Fresh answer")]).await;
    let workspace = client.create_workspace(project.path()).await.unwrap();
    let mut app = App::new(client, fixture().options, workspace);
    enter(&mut app, "/new").await;
    enter(&mut app, "First question").await;
    until_idle(&mut app).await;
    enter(&mut app, "/dump logs.ron").await;
    let text = std::fs::read_to_string(project.path().join("logs.ron")).unwrap();
    let snapshot: celeste_client::SessionSnapshot = ron::from_str(&text).unwrap();
    assert_eq!(Some(snapshot.id), app.thread);
    assert_eq!(snapshot.messages().len(), 2);
    assert!(text.contains("First question") && text.contains("Fresh answer"));
    for path in ["", "../outside.ron", "/outside.ron", "logs.ron"] {
        assert!(app.dump(path).await.is_err());
    }
    server.abort();
}

#[tokio::test]
async fn drafts_follow_their_thread_across_thread_and_session_switches() {
    let dir = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let (client, server) = scripted_server(&dir, vec![]).await;
    let workspace = client.create_workspace(project.path()).await.unwrap();
    let mut app = App::new(client.clone(), fixture().options, workspace);
    enter(&mut app, "/new").await;
    let main = app.thread.unwrap();
    let paste = "one\ntwo\nthree\nfour";
    app.handle(Event::Paste(paste.into())).await.unwrap();
    enter(&mut app, " /threads").await;
    app.handle(key(KeyCode::Enter)).await.unwrap();
    let side = app.thread.unwrap();
    assert_ne!(side, main);
    app.handle(ctrl('z')).await.unwrap();
    assert!(app.input.is_empty());

    enter(&mut app, "side draft /ne").await;
    assert!(app.input.is_empty());
    let other = app.thread.unwrap();
    assert_ne!(other, side);
    enter(&mut app, "other draft /back").await;
    assert!(app.on_list() && app.input.is_empty());
    app.handle(key(KeyCode::Down)).await.unwrap();
    app.handle(key(KeyCode::Enter)).await.unwrap();
    assert_eq!(app.thread, Some(main));
    assert_eq!(message(&app), format!("{paste} "));

    enter(&mut app, "/threads").await;
    enter(&mut app, &format!("#{side}")).await;
    assert_eq!(app.thread, Some(side));
    assert_eq!(message(&app), "side draft ");
    app.reconnect(client).await.unwrap();
    assert_eq!(message(&app), "side draft ");
    enter(&mut app, "/sessions").await;
    app.handle(key(KeyCode::Up)).await.unwrap();
    app.handle(key(KeyCode::Enter)).await.unwrap();
    assert_eq!(app.thread, Some(other));
    assert_eq!(message(&app), "other draft ");
    server.abort();
}

#[tokio::test]
async fn new_session_startup_leaves_an_editable_unsent_draft() {
    let dir = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let (client, server) = scripted_server(&dir, vec![]).await;
    let workspace = client.create_workspace(project.path()).await.unwrap();
    for prompt in ["", "Explain /new"] {
        let mut app = App::new(client.clone(), fixture().options, workspace.clone());
        app.start(Some(prompt.into())).await.unwrap();
        assert!(app.thread.is_some());
        assert!(app.transcript.is_empty());
        assert_eq!(message(&app), prompt);
        app.handle(key(KeyCode::Char('!'))).await.unwrap();
        assert_eq!(message(&app), format!("{prompt}!"));
    }
    server.abort();
}

#[tokio::test]
async fn empty_session_draft_survives_navigation_and_a_blocked_first_send() {
    let dir = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let (client, server) = scripted_server(&dir, vec![]).await;
    let workspace = client.create_workspace(project.path()).await.unwrap();
    let session = client.create_session(workspace.id, "Empty").await.unwrap();
    let mut app = App::new(client.clone(), fixture().options, workspace);
    app.show_sessions().await.unwrap();
    app.handle(key(KeyCode::Enter)).await.unwrap();
    assert!(app.thread.is_none());
    enter(&mut app, "pending /new").await;
    assert!(app.input.is_empty());
    enter(&mut app, "/back").await;
    app.handle(key(KeyCode::Down)).await.unwrap();
    app.handle(key(KeyCode::Enter)).await.unwrap();
    assert_eq!(message(&app), "pending ");

    client.set_auto_approve(session.id, true).await.unwrap();
    let error = app.handle(key(KeyCode::Enter)).await.unwrap_err();
    assert!(error.to_string().contains("turned on elsewhere"));
    assert!(app.thread.is_some());
    assert_eq!(message(&app), "pending ");
    server.abort();
}

#[tokio::test]
async fn thread_picker_follows_live_titles_and_promotes_without_switching() {
    let dir = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let (client, server) = scripted_server(&dir, vec![]).await;
    let workspace = client.create_workspace(project.path()).await.unwrap();
    let mut app = App::new(client.clone(), fixture().options, workspace);
    enter(&mut app, "/new").await;
    let main = app.thread.unwrap();
    enter(&mut app, "/threads").await;
    app.handle(key(KeyCode::Enter)).await.unwrap();
    let side = app.thread.unwrap();
    enter(&mut app, "draft /threads").await;
    app.handle(key(KeyCode::Down)).await.unwrap();
    client.set_thread_title(main, "Main plan").await.unwrap();
    let session = next_event(&mut app).await;
    assert!(matches!(session, ServerEvent::SessionUpdated(_)));
    app.receive(session);
    assert!(!render(&mut app, 96, 24).starts_with("✦ Celeste ⋆ Main plan"));
    let update = next_event(&mut app).await;
    assert!(matches!(&update, ServerEvent::ThreadUpdated(t) if t.id == main));
    app.receive(update);
    client.set_thread_title(side, "Side plan").await.unwrap();
    let update = next_event(&mut app).await;
    app.receive(update);
    let screen = render(&mut app, 96, 24);
    assert!(screen.starts_with("✦ Celeste ⋆ Side plan"));
    for text in [
        "› Side plan",
        "Main plan",
        "Ctrl-P promote",
        "Ctrl-D delete",
    ] {
        assert!(screen.contains(text), "{text}: {screen}");
    }
    assert!(screen.contains(&format!("#{main} · main")));
    assert!(screen.contains(&format!("#{side} · current")));
    type_text(&mut app, "side p").await;
    app.handle(ctrl('p')).await.unwrap();
    assert!(render(&mut app, 96, 24).contains(&format!("#{side} · current · main")));
    app.handle(key(KeyCode::Esc)).await.unwrap();
    enter(&mut app, "/threads").await;
    type_text(&mut app, &format!("#{main}")).await;
    app.handle(ctrl('p')).await.unwrap();
    assert_eq!(app.thread, Some(side));
    assert_eq!(app.session.as_ref().unwrap().main_thread_id, Some(main));
    assert!(render(&mut app, 96, 24).starts_with("✦ Celeste ⋆ Side plan"));
    app.handle(key(KeyCode::Esc)).await.unwrap();
    assert_eq!(app.input.take(), "draft ");
    server.abort();
}

#[tokio::test]
async fn delete_confirms_the_filtered_target_and_recovers_active_or_empty_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let (client, server) = scripted_server(&dir, vec![]).await;
    let workspace = client.create_workspace(project.path()).await.unwrap();
    let mut app = App::new(client.clone(), fixture().options, workspace);
    enter(&mut app, "/new").await;
    let id = app.session.as_ref().unwrap().id;
    enter(&mut app, "/title First").await;
    enter(&mut app, "/threads").await;
    app.handle(key(KeyCode::Enter)).await.unwrap();
    let second = app.thread.unwrap();
    enter(&mut app, "/title Second").await;
    enter(&mut app, "draft /threads").await;
    type_text(&mut app, "first").await;
    app.handle(ctrl('d')).await.unwrap();
    type_text(&mut app, "y").await;
    let screen = render(&mut app, 64, 12);
    assert!(screen.contains("Delete thread?") && screen.contains("First"));
    assert!(screen.contains("Deletes this thread. This cannot be undone."));
    assert!(screen.contains("[Delete Y]  [Cancel N / Esc]"));
    app.handle(key(KeyCode::Esc)).await.unwrap();
    assert_eq!(client.threads(id).await.unwrap().len(), 2);
    app.handle(ctrl('d')).await.unwrap();
    render(&mut app, 64, 12);
    type_text(&mut app, "y").await;
    assert_eq!(app.thread, Some(second));
    assert_eq!(app.session.as_ref().unwrap().main_thread_id, Some(second));
    assert_eq!(client.threads(id).await.unwrap().len(), 1);

    enter(&mut app, "/threads").await;
    app.handle(key(KeyCode::Enter)).await.unwrap();
    let third = app.thread.unwrap();
    assert!(app.input.is_empty());
    let other = client.attach(third).await.unwrap();
    enter(&mut app, "third draft /threads").await;
    app.handle(key(KeyCode::Down)).await.unwrap();
    app.handle(ctrl('d')).await.unwrap();
    render(&mut app, 64, 12);
    assert!(app.handle(key(KeyCode::Char('y'))).await.is_err());
    assert_eq!(app.live.as_ref().unwrap().id(), third);
    assert_eq!(message(&app), "third draft ");
    drop(other);
    app.handle(ctrl('d')).await.unwrap();
    render(&mut app, 64, 12);
    type_text(&mut app, "y").await;
    assert_eq!(app.live.as_ref().unwrap().id(), second);
    assert_eq!(app.current_thread().unwrap().title, "Second");
    assert_eq!(message(&app), "draft ");
    enter(&mut app, "/threads").await;
    app.handle(key(KeyCode::Down)).await.unwrap();
    app.handle(ctrl('d')).await.unwrap();
    render(&mut app, 64, 12);
    type_text(&mut app, "y").await;
    assert!(app.thread.is_none() && app.live.is_none());
    assert!(client.threads(id).await.unwrap().is_empty());
    assert_eq!(app.session.as_ref().unwrap().main_thread_id, None);
    assert!(app.input.is_empty());
    enter(&mut app, "/threads").await;
    app.handle(key(KeyCode::Enter)).await.unwrap();
    assert_eq!(app.session.as_ref().unwrap().main_thread_id, app.thread);
    assert!(app.thread.is_some());
    server.abort();
}

#[tokio::test]
async fn fork_opens_committed_history_and_leaves_the_worker_running() {
    let dir = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let (client, server) = scripted_server(
        &dir,
        vec![
            celeste_core::Script::says("Answer"),
            celeste_core::Script::hanging("partial answer"),
        ],
    )
    .await;
    let workspace = client.create_workspace(project.path()).await.unwrap();
    let mut app = App::new(client.clone(), fixture().options, workspace);
    enter(&mut app, "/new").await;
    let worker = app.thread.unwrap();
    enter(&mut app, "/title Worker").await;
    enter(&mut app, "Original question").await;
    until_idle(&mut app).await;
    enter(&mut app, "Worker question").await;
    while app.transcript.streaming.is_empty() {
        let event = next_event(&mut app).await;
        app.receive(event);
    }
    assert!(app.busy());
    enter(&mut app, "draft /fork").await;
    let fork = app.current_thread().unwrap();
    assert_ne!(fork.id, worker);
    assert_eq!(fork.parent_thread_id, Some(worker));
    assert_eq!(fork.fork_point, 3);
    assert!(!app.busy());
    let screen = render(&mut app, 96, 24);
    assert!(screen.contains(&format!("Fork of #{worker}")) && screen.contains("Original question"));
    assert!(!screen.contains("partial answer"));
    assert!(app.input.is_empty());
    enter(&mut app, "/title Questions").await;
    enter(&mut app, "Side question").await;
    until_idle(&mut app).await;
    assert!(render(&mut app, 96, 24).contains("Side question"));
    enter(&mut app, "fork draft /threads").await;
    let screen = render(&mut app, 96, 24);
    assert!(screen.contains(&format!("current · fork of #{worker}")));
    app.handle(key(KeyCode::Up)).await.unwrap();
    app.handle(key(KeyCode::Enter)).await.unwrap();
    assert_eq!(app.thread, Some(worker));
    assert!(app.busy());
    let screen = render(&mut app, 96, 24);
    assert!(screen.starts_with("✦ Celeste ⋆ Worker"));
    assert!(spinning(&screen));
    assert!(!screen.contains("Side question"));
    enter(&mut app, "/threads").await;
    app.handle(key(KeyCode::Up)).await.unwrap();
    app.handle(ctrl('d')).await.unwrap();
    render(&mut app, 64, 12);
    let error = app.handle(key(KeyCode::Char('y'))).await.unwrap_err();
    assert!(error.to_string().contains("finish"));
    assert_eq!(app.live.as_ref().unwrap().id(), worker);
    app.handle(key(KeyCode::Esc)).await.unwrap();
    assert_eq!(app.input.take(), "draft ");
    app.handle(key(KeyCode::Esc)).await.unwrap();
    until_idle(&mut app).await;
    assert!(!app.busy());
    server.abort();
}

#[tokio::test]
async fn title_errors_keep_the_draft_and_allow_correction() {
    let mut app = fixture();
    for command in ["/title", "/title missing session"] {
        type_text(&mut app, command).await;
        assert!(app.on_list() && app.prompt.is_none());
        app.handle(key(KeyCode::Enter)).await.unwrap();
        assert!(
            app.menus
                .last()
                .is_some_and(|menu| menu.filtered().is_empty())
        );
        app.menus.clear();
    }

    let mut app = fixture();
    start_chat(&mut app);
    type_text(&mut app, "draft /title").await;
    assert!(render(&mut app, 96, 24).contains("Rename current thread · /title <text>"));
    let error = app.handle(key(KeyCode::Enter)).await.unwrap_err();
    assert!(error.to_string().contains("/title <text>"));
    assert!(app.prompt.is_none());
    assert_eq!(message(&app), "draft /title");
    type_text(&mut app, " ").await;
    app.handle(Event::Paste("one\ntwo\nthree\nfour".into()))
        .await
        .unwrap();
    let error = app.handle(key(KeyCode::Enter)).await.unwrap_err();
    assert!(error.to_string().contains("single-line"));
    assert_eq!(message(&app), "draft /title one\ntwo\nthree\nfour");
    app.handle(key(KeyCode::Backspace)).await.unwrap();
    type_text(&mut app, "Retry this").await;
    let error = app.handle(key(KeyCode::Enter)).await.unwrap_err();
    assert!(error.to_string().contains("Could not update session title"));
    assert_eq!(app.session.as_ref().unwrap().title, "Chat");
    assert_eq!(app.input.take(), "draft /title Retry this");
}

#[tokio::test]
async fn compact_requires_an_open_connected_thread_and_keeps_the_draft_on_error() {
    let mut app = fixture();
    type_text(&mut app, "/compact").await;
    app.handle(key(KeyCode::Enter)).await.unwrap();
    assert!(app.on_list());
    assert!(
        app.menus
            .last()
            .is_some_and(|menu| menu.filtered().is_empty())
    );
    app.menus.clear();

    start_chat(&mut app);
    type_text(&mut app, "draft /com").await;
    assert!(render(&mut app, 96, 24).contains("/compact [instructions]"));
    app.handle(key(KeyCode::Tab)).await.unwrap();
    assert_eq!(message(&app), "draft /compact ");
    type_text(&mut app, "Keep Foo").await;
    let error = app.handle(key(KeyCode::Enter)).await.unwrap_err();
    assert_eq!(error.to_string(), "Open a thread first");
    app.thread = Some(ThreadId(1));
    let error = app.handle(key(KeyCode::Enter)).await.unwrap_err();
    assert!(error.to_string().contains("/reconnect"));
    assert_eq!(message(&app), "draft /compact Keep Foo");
    assert!(!app.busy());
}

#[tokio::test]
async fn manual_compaction_preserves_history_and_draft_across_reattach_and_cancel() {
    use celeste_core::Script;

    let mut answer = Script::says("Original answer");
    answer.message.as_mut().unwrap().usage = Some(Usage {
        input_tokens: 900,
        output_tokens: 40,
        ..Usage::default()
    });
    let scripts = vec![
        answer,
        Script::says("Private checkpoint"),
        Script::says("Second answer"),
        Script::hanging("Partial checkpoint"),
    ];
    let dir = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let (client, server) = scripted_server(&dir, scripts).await;
    let workspace = client.create_workspace(project.path()).await.unwrap();
    let mut app = App::new(client.clone(), fixture().options, workspace);
    tokio::time::timeout(Duration::from_secs(10), async {
        enter(&mut app, "/new").await;
        enter(&mut app, "/threads").await;
        app.handle(key(KeyCode::Enter)).await.unwrap();
        type_text(&mut app, "/compact").await;
        let error = app.handle(key(KeyCode::Enter)).await.unwrap_err();
        assert!(error.to_string().contains("No new messages"));
        assert_eq!(app.input.take(), "/compact");

        enter(&mut app, "Original question").await;
        until_idle(&mut app).await;
        assert!(render(&mut app, 96, 24).contains("940 tokens"));
        enter(&mut app, "Draft  /COMPACT Ignore Foo /quit").await;
        assert!(app.busy() && !app.quit);
        assert_eq!(message(&app), "Draft  ");
        assert!(spinning(&render(&mut app, 96, 24)));
        until_idle(&mut app).await;
        assert!(!app.busy());
        let screen = render(&mut app, 96, 24);
        // The server records the compaction and its instructions.
        assert!(screen.contains("✦ compact 2 messages"), "{screen}");
        app.handle(click(&screen, "✦ compact")).await.unwrap();
        let screen = render(&mut app, 96, 24);
        assert!(screen.contains("Ignore Foo /quit"), "{screen}");
        assert!(screen.contains("Original answer"));
        assert!(
            screen
                .lines()
                .take_while(|s| !s.trim().is_empty())
                .any(|s| s.contains('~'))
        );
        assert!(!screen.contains("900 in"));

        app.reconnect(client).await.unwrap();
        let screen = render(&mut app, 96, 24);
        assert!(screen.contains("✦ compact"), "{screen}");
        app.handle(click(&screen, "✦ compact")).await.unwrap();
        let screen = render(&mut app, 96, 24);
        assert!(screen.contains("Ignore Foo /quit"), "{screen}");
        assert!(!screen.contains("900 in"));
        assert_eq!(app.input.take(), "Draft  ");
        type_text(&mut app, "/compact Keep IDs").await;
        let error = app.handle(key(KeyCode::Enter)).await.unwrap_err();
        assert!(error.to_string().contains("No new messages"));
        assert_eq!(app.input.take(), "/compact Keep IDs");

        enter(&mut app, "Second question").await;
        until_idle(&mut app).await;
        enter(&mut app, "keep /compact").await;
        let started = app.live.as_mut().unwrap().next().await.unwrap();
        assert!(matches!(
            started.kind,
            EventKind::CompactionStarted {
                automatic: false,
                ..
            }
        ));
        app.receive(ServerEvent::Agent(started));
        type_text(&mut app, "/compact").await;
        let error = app.handle(key(KeyCode::Enter)).await.unwrap_err();
        assert!(error.to_string().contains("busy"));
        app.handle(key(KeyCode::Esc)).await.unwrap();
        until_idle(&mut app).await;
        assert!(!app.busy());
        let screen = render(&mut app, 96, 24);
        assert!(screen.contains("Compaction cancelled"));
        assert!(screen.contains("Second answer") && !screen.contains("Partial checkpoint"));
        assert_eq!(app.input.take(), "keep /compact");
    })
    .await
    .unwrap();
    server.abort();
}

#[test]
fn automatic_compaction_updates_the_estimate_without_ending_the_turn() {
    let mut app = fixture();
    start_chat(&mut app);
    app.options.context_window = Some(100);
    app.transcript.commit(Message::user("Original question"));
    app.transcript.commit(Message::assistant("Original answer"));
    app.transcript.commit(Message::user("Next question"));
    let event = |kind| ServerEvent::Agent(AgentEvent::new(ThreadId(1), kind));
    let compaction = CompactionId(0);
    app.receive(event(EventKind::CompactionStarted {
        id: compaction,
        automatic: true,
        instructions: None,
    }));
    assert!(spinning(&render(&mut app, 96, 24)));
    app.receive(event(EventKind::CompactionEnded {
        id: compaction,
        outcome: CompactionOutcome::Completed {
            summary: "Hidden".into(),
            covered_messages: 2,
            estimated_tokens: 25,
        },
    }));
    assert!(app.busy() && app.transcript.can_compact());
    app.receive(event(EventKind::Delta {
        delta: Delta::text("Next answer"),
    }));
    let screen = render(&mut app, 96, 24);
    assert!(screen.contains("~25% context"));
    assert!(spinning(&screen) && !screen.contains("Hidden"));
    app.receive(event(EventKind::Committed {
        content: Message::assistant("Next answer").with_usage(Usage {
            input_tokens: 30,
            output_tokens: 2,
            ..Usage::default()
        }),
    }));
    app.receive(event(EventKind::Idle {
        reason: IdleReason::TurnComplete,
    }));
    assert!(!app.busy());
    assert!(render(&mut app, 96, 24).contains("32% context"));
}

#[test]
fn failed_compaction_retains_context_and_error_after_idle() {
    let mut app = fixture();
    start_chat(&mut app);
    let event = |kind| ServerEvent::Agent(AgentEvent::new(ThreadId(1), kind));
    app.transcript
        .commit(Message::assistant("original").with_usage(Usage {
            input_tokens: 70,
            ..Usage::default()
        }));
    let compaction = CompactionId(0);
    app.receive(event(EventKind::CompactionStarted {
        id: compaction,
        automatic: false,
        instructions: None,
    }));
    app.receive(event(EventKind::CompactionEnded {
        id: compaction,
        outcome: CompactionOutcome::Failed {
            error: "Provider unavailable".into(),
        },
    }));
    app.receive(event(EventKind::Failed {
        error: "Provider unavailable".into(),
    }));
    app.receive(event(EventKind::Idle {
        reason: IdleReason::AwaitingInput,
    }));
    assert!(!app.busy());
    assert!(matches!(app.notice, Some(Notice::Error(_))));
    let screen = render(&mut app, 96, 24);
    assert!(screen.contains("Context unchanged: Provider unavailable"));
    assert!(screen.contains("original") && screen.contains("70 tokens"));
}

#[tokio::test]
async fn tab_completes_argument_commands_without_running_them() {
    let mut app = fixture();
    start_chat(&mut app);
    for (prefix, name) in [("ti", "title"), ("worke", "worker"), ("mo", "model")] {
        type_text(&mut app, &format!("draft /{prefix}")).await;
        app.handle(key(KeyCode::Tab)).await.unwrap();
        assert!(app.prompt.is_none() && app.menus.is_empty());
        assert_eq!(app.input.take(), format!("draft /{name} "));
    }
}

#[test]
fn removed_reasoning_and_subagents_commands_are_not_suggested() {
    let commands = &crate::commands::chat::COMMANDS;
    assert!(commands.lookup("reasoning").is_none());
    assert!(commands.lookup("subagents").is_none());
}
#[tokio::test]
async fn inline_model_validates_before_the_first_message_and_allows_correction() {
    let dir = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let (client, server) = scripted_server(&dir, vec![]).await;
    let workspace = client.create_workspace(project.path()).await.unwrap();
    let mut app = App::new(
        client.clone(),
        SessionOptions::new("provider", "missing"),
        workspace,
    );
    enter(&mut app, "/new").await;
    let id = app.session.as_ref().unwrap().id;
    assert!(app.thread.is_none() && app.live.is_none());
    assert!(render(&mut app, 96, 24).contains("Check /model"));
    enter(&mut app, "/title Seed").await;
    assert_eq!(app.session.as_ref().unwrap().title, "Seed");
    type_text(&mut app, "draft /model other:").await;
    let error = app.handle(key(KeyCode::Enter)).await.unwrap_err();
    assert!(error.to_string().contains("/model"));
    assert_eq!(message(&app), "draft /model other:");
    type_text(&mut app, "missing").await;
    let error = app.handle(key(KeyCode::Enter)).await.unwrap_err();
    assert!(error.to_string().contains("not registered for other"));
    assert_eq!(message(&app), "draft /model other:missing");
    assert_eq!(app.options.provider, "provider");
    assert_eq!(app.options.model, "missing");

    enter(&mut app, ":variant").await;
    assert_eq!(app.options.provider, "other");
    assert_eq!(app.options.model, "missing:variant");
    assert_eq!(message(&app), "draft ");
    enter(&mut app, "/model xyz").await;
    assert_eq!(app.options.provider, "other");
    assert_eq!(app.options.model, "xyz");
    enter(&mut app, "/model").await;
    assert!(render(&mut app, 96, 24).contains("✦ Model"));
    app.handle(key(KeyCode::Esc)).await.unwrap();
    assert_eq!(app.input.take(), "draft ");
    assert!(client.threads(id).await.unwrap().is_empty());
    enter(&mut app, "/threads").await;
    app.handle(key(KeyCode::Enter)).await.unwrap();
    assert_eq!(app.current_thread().unwrap().title, "Seed");
    assert_eq!(app.session.as_ref().unwrap().main_thread_id, app.thread);
    server.abort();
}

#[tokio::test]
async fn picker_and_nested_prompt_capture_clicks_over_tool_rows() {
    let dir = tempfile::tempdir().unwrap();
    let (client, _server) = scripted_server(&dir, vec![]).await;
    let mut app = App::new(client, fixture().options, fixture().workspace);
    start_chat(&mut app);
    app.transcript.commit(Message::user("history\n".repeat(8)));
    app.transcript.commit(Message::tool_use(vec![ToolCall::new(
        "one",
        "read",
        json!({"path":"hidden.txt"}),
    )]));
    enter(&mut app, "draft /model").await;
    app.handle(ctrl('b')).await.unwrap();
    let prompt = render(&mut app, 96, 24);
    assert!(prompt.contains("✦ Reasoning budget"));
    assert!(prompt.contains("› draft") && prompt.contains("✧ read hidden.txt"));
    app.handle(click(&prompt, "✧ read")).await.unwrap();
    app.handle(key(KeyCode::PageDown)).await.unwrap();
    app.handle(key(KeyCode::Esc)).await.unwrap();
    let small = render(&mut app, 32, 10);
    assert!(small.contains("← default →"));
    app.handle(ctrl('b')).await.unwrap();
    enter(&mut app, "2048").await;
    assert_eq!(app.options.reasoning, Some(Reasoning::Budget(2048)));
    let final_screen = render(&mut app, 96, 24);
    assert!(!final_screen.contains("\"path\""), "{final_screen}");
    assert_eq!(app.input.take(), "draft ");
}

#[tokio::test]
async fn model_picker_shows_short_names_and_selects_full_ids_from_one_row() {
    use crate::menu::{Action, Choice, Menu};

    let dir = tempfile::tempdir().unwrap();
    let (client, _server) = scripted_server(&dir, vec![]).await;
    let mut app = App::new(client, fixture().options, fixture().workspace);
    let id = "accounts/fireworks/models/deepseek-v4p1-flash";
    let details = "fireworks-ai · 128k context";
    let choices = vec![Choice::new(
        id,
        details,
        Action::Model("fireworks-ai".into(), id.into()),
    )];
    app.menus.push(Menu::new("Models", choices));
    let picker = render(&mut app, 60, 16);
    assert!(!picker.contains("accounts/"));
    assert!(
        picker
            .lines()
            .any(|line| line.contains("› fireworks-ai • deepseek-v4p1-flash"))
    );
    assert!(picker.lines().all(|line| !line.contains("128k context")));
    type_text(&mut app, "accounts/").await;
    let picker = render(&mut app, 60, 16);
    app.handle(click(&picker, "deepseek-v4p1-flash"))
        .await
        .unwrap();
    assert_eq!(app.options.model, id);
}

#[tokio::test]
async fn model_dialog_filters_and_accepts_manual_ids_from_the_session_list() {
    let dir = tempfile::tempdir().unwrap();
    let (client, server) = scripted_server(&dir, vec![]).await;
    let mut app = App::new(client, fixture().options, fixture().workspace);
    enter(&mut app, "/model").await;
    let picker = render(&mut app, 96, 24);
    assert!(picker.contains("✦ Model"));
    assert!(picker.contains("No sessions yet"));
    let bounds = app.menu_area;
    type_text(&mut app, "zzz").await;
    assert!(render(&mut app, 96, 24).contains("No matches"));
    assert_eq!(app.menu_area, bounds);
    for _ in 0..3 {
        app.handle(key(KeyCode::Backspace)).await.unwrap();
    }
    let picker = render(&mut app, 96, 24);
    app.handle(click(&picker, "Enter a model ID"))
        .await
        .unwrap();
    assert!(render(&mut app, 96, 24).contains("✦ Provider and model"));
    enter(&mut app, "new:custom").await;
    assert_eq!(app.options.provider, "new");
    assert_eq!(app.options.model, "custom");
    assert!(!render(&mut app, 96, 24).contains('╭'));
    server.abort();
}

#[tokio::test]
async fn literal_slashes_are_sent_as_messages_without_executing_commands() {
    async fn assert_sent(app: &mut App, expected: &str) {
        app.handle(key(KeyCode::Enter)).await.unwrap();
        assert!(!app.quit && app.input.is_empty(), "{expected}");
        let live = app.live.as_mut().unwrap();
        let mut messages = Vec::new();
        loop {
            match live.next().await.unwrap().kind {
                EventKind::Committed { content } if content.role == celeste_core::Role::User => {
                    messages.push(content.text());
                }
                EventKind::Idle { .. } => break,
                EventKind::Failed { error } => panic!("{error}"),
                _ => (),
            }
        }
        assert_eq!(messages, [expected]);
    }

    let dir = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let literal = [
        "/quit later",
        "`use /title Foo`",
        "/unknown",
        "see /tmp/quit",
    ];
    let scripts = vec![celeste_core::Script::says("ok"); literal.len() + 4];
    let (client, server) = scripted_server(&dir, scripts).await;
    let workspace = client.create_workspace(project.path()).await.unwrap();
    let mut app = App::new(client, fixture().options, workspace);
    enter(&mut app, "/new").await;
    tokio::time::timeout(Duration::from_secs(10), async {
        for text in literal {
            type_text(&mut app, text).await;
            assert_sent(&mut app, text).await;
        }
        type_text(&mut app, r"explain \/quit").await;
        assert_sent(&mut app, "explain /quit").await;
        app.handle(Event::Paste("/title pasted".into()))
            .await
            .unwrap();
        assert_sent(&mut app, "/title pasted").await;
        type_text(&mut app, "/title ").await;
        app.handle(Event::Paste("first\nsecond".into()))
            .await
            .unwrap();
        assert_sent(&mut app, "/title first\nsecond").await;
        type_text(&mut app, "/title").await;
        app.handle(key(KeyCode::Esc)).await.unwrap();
        type_text(&mut app, " literal").await;
        assert_sent(&mut app, "/title literal").await;
    })
    .await
    .unwrap();
    server.abort();
}

#[test]
fn redrawing_table_over_a_rule_skips_the_second_cell_of_a_wide_emoji() {
    let mut app = fixture();
    start_chat(&mut app);
    let mut terminal = Terminal::new(TestBackend::new(60, 18)).unwrap();
    app.transcript.streaming =
        "Provider | Result | Duration\n---|---|---:\nMistral | ⚠️ Missing API key | —".into();
    let previous = terminal
        .draw(|frame| app.draw(frame))
        .unwrap()
        .buffer
        .clone();
    // Move the warning onto what was the bottom border in the previous frame.
    app.transcript.streaming.insert_str(0, "# Results\n");
    let next = terminal.draw(|frame| app.draw(frame)).unwrap().buffer;
    let updates = previous.diff(next);
    let &(x, y, _) = updates
        .iter()
        .find(|(_, _, cell)| cell.symbol() == "⚠️")
        .unwrap();
    assert_eq!(previous[(x + 1, y)].symbol(), "─");
    assert!(
        !updates
            .iter()
            .any(|&(col, row, _)| (col, row) == (x + 1, y))
    );
}

#[tokio::test]
async fn approval_dialog_overlays_history_and_preserves_the_draft_until_settled() {
    let mut app = fixture();
    start_chat(&mut app);
    app.transcript
        .commit(Message::user("\n\nMake a change\r\n"));
    app.transcript
        .commit(Message::assistant("\nChecking\n\nnow\n"));
    type_text(&mut app, "draft").await;
    let request = Approval {
        subagent: None,
        id: 7,
        call: ToolCall::new("a", "write", json!({"path": "test", "content": "payload"})),
        reason: None,
    };
    app.receive(ServerEvent::Approval(request.clone()));
    app.receive(ServerEvent::Approval(request));
    app.receive(ServerEvent::Settled(6));
    // Leave enough room above the padded dialog to keep history in view.
    let screen = render(&mut app, 68, 24);
    let rows: Vec<_> = screen.lines().map(str::trim_end).collect();
    assert!(
        rows.windows(3)
            .any(|window| window == ["", "You", "Make a change"])
    );
    assert!(
        rows.iter()
            .any(|row| row.starts_with("╭ ✦ Approve write? ✦ "))
    );
    assert!(rows.iter().any(|row| row.starts_with("╰")));
    assert_eq!(rows.last(), Some(&"› draft"));
    assert!(screen.contains("overwrites"));
    assert!(screen.contains("Path: \"test\""));
    assert!(screen.contains("payload"));
    assert!(screen.contains("[Approve Ctrl-Y]  [Deny Ctrl-N]"));
    let stale = click(&screen, "Approve Ctrl-Y");
    type_text(&mut app, "yes").await;
    app.handle(key(KeyCode::Enter)).await.unwrap();
    app.handle(Event::Paste("y".into())).await.unwrap();
    assert_eq!(app.approvals.len(), 1);
    app.receive(ServerEvent::Settled(7));
    assert!(app.approvals.is_empty());
    app.handle(stale).await.unwrap();
    assert!(!render(&mut app, 68, 20).contains("Approve write?"));
    assert_eq!(app.input.take(), "draft");
}

async fn enter(app: &mut App, text: &str) {
    type_text(app, text).await;
    app.handle(key(KeyCode::Enter)).await.unwrap();
}

fn ctrl(c: char) -> Event {
    Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
}

#[tokio::test]
async fn auto_approve_toggles_immediately_without_a_dialog() {
    use celeste_core::ScriptedModel;
    use celeste_server::Server;
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let listener = Server::load_or_init_in(dir.path())
        .unwrap()
        .with_configured_workspace()
        .unwrap()
        .with_resolver(|_, _| Ok(Arc::new(ScriptedModel::new(vec![]))))
        .bind()
        .await
        .unwrap();
    let client = Client::local_in(dir.path()).unwrap();
    let server = tokio::spawn(listener.serve());
    let workspace = client.create_workspace(project.path()).await.unwrap();
    let mut app = App::new(
        client.clone(),
        SessionOptions::new("scripted", "scripted"),
        workspace.clone(),
    );

    // On the session list the label toggles the next-session setting.
    enter(&mut app, "/auto-approve").await;
    assert!(app.auto_approve());
    let screen = render(&mut app, 120, 24);
    assert!(screen.contains("Next session: auto-approve ON"));
    for phrase in ["?", "Ctrl-E", "Enlarge"] {
        assert!(!screen.contains(phrase), "{phrase}: {screen}");
    }
    let narrow = render(&mut app, 32, 12);
    assert!(narrow.lines().next().unwrap().contains("Auto-approve ON"));
    assert!(narrow.lines().nth(1).unwrap().trim().is_empty());
    let screen = render(&mut app, 120, 24);
    app.handle(click(&screen, "Next session: auto-approve ON"))
        .await
        .unwrap();
    assert!(!app.auto_approve());
    let screen = render(&mut app, 120, 24);
    assert!(!screen.contains("Next session: auto-approve ON"));
    enter(&mut app, "/auto-approve").await;
    assert!(app.auto_approve());
    enter(&mut app, "/auto-approve").await;
    assert!(!app.auto_approve());

    // Inside a session, clicking the header label flips the session's setting
    // and the server persists it.
    enter(&mut app, "/auto-approve").await;
    enter(&mut app, "/new").await;
    let id = app.session.as_ref().unwrap().id;
    let screen = render(&mut app, 120, 24);
    assert!(screen.contains("Auto-approve ON"));
    app.handle(click(&screen, "Auto-approve ON")).await.unwrap();
    assert!(!app.auto_approve());
    assert!(!client.sessions(workspace.id).await.unwrap()[0].auto_approve);
    let screen = render(&mut app, 120, 24);
    assert!(screen.contains("Auto-approve OFF"));
    assert!(!screen.contains("?"));
    app.handle(click(&screen, "Auto-approve OFF"))
        .await
        .unwrap();
    assert!(app.auto_approve());
    assert!(client.sessions(workspace.id).await.unwrap()[0].auto_approve);
    assert_eq!(app.session.as_ref().unwrap().id, id);
    assert!(app.approvals.is_empty());
    server.abort();
}

#[test]
fn wrapped_header_leaves_review_actions_visible_on_short_screens() {
    let mut app = fixture();
    start_chat(&mut app);
    app.session.as_mut().unwrap().title = "A session title that needs a row".into();
    app.options.model = "provider/long-model-name-here".into();
    app.workspace.directory = Some("/projects/long-workspace-name".into());
    app.receive(ServerEvent::Approval(Approval {
        subagent: None,
        id: 1,
        call: ToolCall::new("a", "read", json!({"path": "/external/private"})),
        reason: None,
    }));
    let screen = render(&mut app, 36, 10);
    assert!(screen.contains("Reading outside the workspace"));
    assert!(screen.contains("[Deny Ctrl-N]"));
}

#[tokio::test]
async fn review_requires_the_entire_command_and_resets_for_the_next_call() {
    let mut app = fixture();
    start_chat(&mut app);
    type_text(&mut app, "draft keep").await;
    render(&mut app, 80, 24);
    let command = format!("echo {}\necho done", "z".repeat(500));
    app.receive(ServerEvent::Approval(Approval {
        subagent: None,
        id: 11,
        call: ToolCall::new(
            "a",
            "bash",
            json!({"command": command, "unsandboxed": true}),
        ),
        reason: None,
    }));
    app.receive(ServerEvent::Approval(Approval {
        subagent: None,
        id: 12,
        call: ToolCall::new("b", "read", json!({"path": "/external/private"})),
        reason: None,
    }));
    let mut screen = render(&mut app, 48, 12);
    assert!(screen.contains("Unsandboxed command with your user"));
    assert!(screen.contains("privileges. It can delete files"));
    assert!(screen.contains("Command: \"echo"));
    assert!(screen.contains("[Deny Ctrl-N]"));
    assert!(!screen.contains("[Approve Ctrl-Y]"));
    app.handle(ctrl('y')).await.unwrap();
    for _ in 0..8 {
        app.handle(key(KeyCode::PageDown)).await.unwrap();
    }
    assert!(render(&mut app, 48, 12).contains("review to end"));
    for _ in 0..8 {
        if app.reviewed.is_some() {
            break;
        }
        app.handle(key(KeyCode::PageDown)).await.unwrap();
        screen = render(&mut app, 48, 12);
    }
    assert!(screen.contains(r#"\necho done""#));
    assert_eq!(app.reviewed, Some(11));
    let stale = click(&screen, "Approve Ctrl-Y");
    app.receive(ServerEvent::Settled(11));
    app.handle(stale).await.unwrap();
    app.handle(ctrl('y')).await.unwrap();
    let screen = render(&mut app, 96, 24);
    assert!(screen.contains("Reading outside the workspace"));
    assert!(screen.contains("/external/private"));
    app.receive(ServerEvent::Settled(12));
    let screen = render(&mut app, 96, 24);
    assert!(screen.contains("Auto-approve OFF"));
    assert!(!screen.contains("Auto-approve this session?"));
    assert_eq!(app.input.take(), "draft keep");
}

#[test]
fn review_status_lives_in_the_tool_row_and_reason_stays_inline() {
    let mut app = fixture();
    start_chat(&mut app);
    app.transcript.commit(Message::tool_use(vec![ToolCall::new(
        "a",
        "write",
        json!({"path": "/outside", "content": "x"}),
    )]));
    let screen = render(&mut app, 96, 24);
    assert!(screen.contains("✧ write /outside"), "{screen}");
    app.receive(ServerEvent::Review(ReviewEvent::Started {
        call_id: "a".into(),
        tool: "write".into(),
        gate_reason: "path outside the workspace".into(),
    }));
    let screen = render(&mut app, 96, 24);
    assert!(screen.contains("◇ write /outside"), "{screen}");
    assert!(!screen.contains("Reviewing write"), "{screen}");
    app.receive(ServerEvent::Review(ReviewEvent::Finished {
        call_id: "a".into(),
        tool: "write".into(),
        decision: ReviewDecision::Ask,
        reason: "outside write needs consent".into(),
    }));
    let screen = render(&mut app, 96, 24);
    assert!(screen.contains("✧ write /outside"), "{screen}");
    assert!(!screen.contains("Reviewer needs approval"), "{screen}");
    app.receive(ServerEvent::Approval(Approval {
        subagent: None,
        id: 5,
        call: ToolCall::new("a", "write", json!({"path": "/outside", "content": "x"})),
        reason: Some("outside write needs consent".into()),
    }));
    let screen = render(&mut app, 96, 24);
    assert!(
        screen.contains("Reviewer: outside write needs consent"),
        "{screen}"
    );
    app.receive(ServerEvent::Settled(5));
}

#[test]
fn review_status_handles_events_before_the_tool_row_exists() {
    let mut app = fixture();
    start_chat(&mut app);
    app.receive(ServerEvent::Review(ReviewEvent::Started {
        call_id: "a".into(),
        tool: "write".into(),
        gate_reason: "path outside the workspace".into(),
    }));
    app.transcript.commit(Message::tool_use(vec![ToolCall::new(
        "a",
        "write",
        json!({"path": "/outside", "content": "x"}),
    )]));
    let screen = render(&mut app, 96, 24);
    assert!(screen.contains("◇ write /outside"), "{screen}");
    app.receive(ServerEvent::Review(ReviewEvent::Failed {
        call_id: "a".into(),
        tool: "write".into(),
        error: "provider offline".into(),
    }));
    let screen = render(&mut app, 96, 24);
    assert!(screen.contains("✧ write /outside"), "{screen}");
}

#[test]
fn review_identifies_host_actions_and_file_targets_and_rejects_missing_commands() {
    let mut app = fixture();
    start_chat(&mut app);
    for (name, args, risk, target) in [
        (
            "bash",
            json!({"command":"build", "unsandboxed": true}),
            "Unsandboxed command",
            "Command: \"build\"",
        ),
        (
            "host_info",
            json!({"command":"clock"}),
            "Configured host probe",
            "Probe name: \"clock\"",
        ),
        (
            "edit",
            json!({"path":"/outside/data"}),
            "outside the workspace",
            "Path: \"/outside/data\"",
        ),
        (
            "read",
            json!({"path":"/a\u{202e}b\t"}),
            "sensitive",
            r#"Path: "/a\u{202e}b\t""#,
        ),
    ] {
        app.receive(ServerEvent::Approval(Approval {
            subagent: None,
            id: 8,
            call: ToolCall::new("a", name, args),
            reason: None,
        }));
        let screen = render(&mut app, 96, 20);
        assert!(screen.contains(risk) && screen.contains(target), "{screen}");
        assert_eq!(app.reviewed, Some(8));
        app.receive(ServerEvent::Settled(8));
    }
    app.receive(ServerEvent::Approval(Approval {
        subagent: None,
        id: 9,
        call: ToolCall::new("a", "bash", json!({"command":null, "unsandboxed": true})),
        reason: None,
    }));
    assert!(render(&mut app, 96, 20).contains("cannot approve"));
    assert_eq!(app.reviewed, None);
}

#[tokio::test]
async fn session_policy_and_write_approval_round_trip_through_the_client() {
    use celeste_core::{Script, ScriptedModel};
    use celeste_server::Server;
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    celeste_server::Config {
        title_model: celeste_server::config::TitleModel::Disabled,
        ..Default::default()
    }
    .save(&dir.path().join(celeste_server::Config::FILE_NAME))
    .unwrap();
    let project_dir = tempfile::tempdir().unwrap();
    let project = project_dir.path();
    let outside = tempfile::tempdir().unwrap();
    let notes = outside.path().canonicalize().unwrap().join("notes");
    let denied = outside.path().canonicalize().unwrap().join("denied");
    let model = Arc::new(ScriptedModel::new(vec![
        Script::calls(vec![ToolCall::new(
            "1",
            "write",
            json!({"path":notes, "content":"reviewed"}),
        )]),
        Script::calls(vec![ToolCall::new(
            "2",
            "write",
            json!({"path":denied, "content":"not allowed"}),
        )]),
        Script::calls(vec![ToolCall::new("3", "read", json!({"path":notes}))]),
        Script::calls(vec![ToolCall::new("4", "read", json!({"path":notes}))]),
        Script::says("Done"),
        Script::says(
            r#"{"summary":"Notes are ready","completed":["Wrote notes"],"in_progress":[],"blockers":[],"next_steps":[]}"#,
        ),
    ]));
    let listener = Server::load_or_init_in(dir.path())
        .unwrap()
        .with_configured_workspace()
        .unwrap()
        .with_resolver(move |_, _| Ok(model.clone()))
        .bind()
        .await
        .unwrap();
    let client = Client::local_in(dir.path()).unwrap();
    let server = tokio::spawn(listener.serve());
    tokio::time::timeout(Duration::from_secs(10), async {
        let cwd = std::env::current_dir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let other_space = client.create_workspace(other.path()).await.unwrap();
        let existing = client
            .create_session(other_space.id, "Earlier work")
            .await
            .unwrap();
        let options = SessionOptions::new("scripted", "scripted");
        let main = client
            .create_thread(existing.id, options.clone())
            .await
            .unwrap()
            .id();
        client
            .create_thread(existing.id, options.clone())
            .await
            .unwrap();
        let workspace = client.create_workspace(project).await.unwrap();
        let mut app = App::new(client.clone(), options, workspace.clone());
        app.show_sessions().await.unwrap();
        assert!(app.on_list());
        assert!(render(&mut app, 96, 24).contains("No sessions yet"));
        assert_eq!(app.workspace.id, workspace.id);
        enter(&mut app, "/new").await;
        enter(&mut app, "Write notes").await;
        assert_eq!(app.session.as_ref().unwrap().workspace_id, workspace.id);
        assert!(!app.auto_approve());
        let mut reviews = 0;
        loop {
            let event = app.live.as_mut().unwrap().next_event().await.unwrap();
            let done =
                matches!(&event, ServerEvent::Agent(e) if matches!(e.kind, EventKind::Idle { .. }));
            app.receive(event);
            if done {
                break;
            }
            if !app.approvals.is_empty() {
                reviews += 1;
                app.handle(ctrl('y')).await.unwrap();
                assert_eq!(app.approvals.len(), 1);
                let review = render(&mut app, 96, 24);
                assert!(review.contains("Write notes"));
                assert!(
                    review.contains("✧ write") || review.contains("✧ read"),
                    "{review}"
                );
                let decision = match reviews {
                    1 => {
                        assert!(!notes.exists());
                        assert!(review.contains("reviewed"));
                        click(&review, "Approve Ctrl-Y")
                    }
                    2 => {
                        assert!(review.contains("not allowed"));
                        click(&review, "Deny Ctrl-N")
                    }
                    3 => ctrl('y'),
                    4 => ctrl('n'),
                    _ => panic!("unexpected review"),
                };
                app.handle(decision).await.unwrap();
                assert!(app.approvals.is_empty());
            }
        }
        assert_eq!(reviews, 4);
        assert_eq!(std::fs::read_to_string(&notes).unwrap(), "reviewed");
        assert!(!denied.exists());
        let chat = render(&mut app, 96, 24);
        let write_done = format!("✦ write {}", notes.display());
        let write_denied = format!("✕ write {}", denied.display());
        let read_done = format!("✦ read {}", notes.display());
        let read_denied = format!("✕ read {}", notes.display());
        let rows: Vec<_> = chat.lines().map(str::trim_end).collect();
        let start = rows.iter().position(|row| *row == "You").unwrap() - 1;
        assert_eq!(
            &rows[start..start + 12],
            &[
                "",
                "You",
                "Write notes",
                "",
                write_done.as_str(),
                write_denied.as_str(),
                read_done.as_str(),
                read_denied.as_str(),
                "",
                "Celeste",
                "Done",
                ""
            ]
        );
        assert!(!chat.contains("not allowed"));
        assert_eq!(app.session.as_ref().unwrap().title, "Write notes");
        enter(&mut app, "/status").await;
        assert!(app.status_pending());
        let result = app.status.as_mut().unwrap().await;
        app.finish_status(result);
        // The server records the status lifecycle and broadcasts it as items.
        loop {
            let event = app.live.as_mut().unwrap().next_event().await.unwrap();
            let received = matches!(
                event,
                ServerEvent::Item(HistoryItem::Custom(ServerExtension::Status(
                    StatusRecord::Received { .. }
                )))
            );
            app.receive(event);
            if received {
                break;
            }
        }
        assert!(render(&mut app, 96, 24).contains("Notes are ready"));
        enter(&mut app, "/auto-approve").await;
        assert!(app.auto_approve());
        assert!(client.sessions(workspace.id).await.unwrap()[0].auto_approve);
        enter(&mut app, "/status").await;
        app.handle(key(KeyCode::Left)).await.unwrap();
        assert!(app.on_list());
        assert!(!app.status_pending());
        assert_eq!(app.sessions.len(), 1);
        assert_eq!(app.sessions[0].workspace_id, workspace.id);
        let list = render(&mut app, 96, 24);
        assert!(!list.contains("Auto-approve"));
        assert!(!list.contains("Earlier work"));
        let row = list
            .lines()
            .position(|line| line.contains("Write notes"))
            .unwrap();
        assert_eq!(app.session_rows, [(row as u16, 0)]);
        app.handle(key(KeyCode::Enter)).await.unwrap();
        assert!(app.auto_approve());
        assert!(render(&mut app, 96, 24).contains("Done"));
        enter(&mut app, "/auto-approve").await;
        assert!(!app.auto_approve());
        assert!(!client.sessions(workspace.id).await.unwrap()[0].auto_approve);
        enter(&mut app, "/back").await;
        enter(&mut app, "/workspaces").await;
        enter(&mut app, &other_space.name).await;
        assert!(render(&mut app, 96, 24).contains("Earlier work"));
        app.handle(key(KeyCode::Right)).await.unwrap();
        assert_eq!(app.thread, Some(main));
        assert_eq!(app.workspace, other_space);
        app.handle(key(KeyCode::Left)).await.unwrap();
        assert_eq!(app.sessions[0].id, existing.id);
        type_text(&mut app, "x").await;
        assert!(render(&mut app, 64, 12).contains("Delete session?"));
        app.handle(key(KeyCode::Down)).await.unwrap();
        app.handle(key(KeyCode::Esc)).await.unwrap();
        assert_eq!(app.selected, 0);
        assert_eq!(app.sessions.len(), 1);
        type_text(&mut app, "d").await;
        assert!(render(&mut app, 64, 12).contains("Earlier work"));
        type_text(&mut app, "y").await;
        assert!(app.sessions.is_empty());
        assert!(client.sessions(other_space.id).await.unwrap().is_empty());
        assert!(client.threads(existing.id).await.unwrap().is_empty());
        assert!(client.attach(main).await.is_err());
        enter(&mut app, "/auto-approve").await;
        render(&mut app, 96, 24);
        assert!(app.auto_approve());
        assert!(app.on_list());
        enter(&mut app, "/new").await;
        assert_eq!(app.session.as_ref().unwrap().workspace_id, other_space.id);
        assert!(app.auto_approve());
        enter(&mut app, "/new").await;
        assert!(!app.auto_approve());
        assert_eq!(std::env::current_dir().unwrap(), cwd);
    })
    .await
    .unwrap();
    server.abort();
}

#[test]
fn computing_follows_streaming_text_until_commit() {
    let mut app = fixture();
    start_chat(&mut app);
    let event = |kind| ServerEvent::Agent(AgentEvent::new(ThreadId(1), kind));
    app.receive(event(EventKind::ReasoningRequested));
    assert!(render(&mut app, 80, 20).contains("☾ computing"));
    for text in ["I'll check", " the implementation."] {
        app.receive(event(EventKind::Delta {
            delta: Delta::text(text),
        }));
        let screen = render(&mut app, 80, 20);
        assert_eq!(screen.matches("☾ computing").count(), 1, "{screen}");
        let (before, _) = screen.split_once("☾ computing").unwrap();
        assert!(before.contains(text), "{screen}");
    }
    app.receive(event(EventKind::Committed {
        content: Message::assistant("I'll check the implementation."),
    }));
    let screen = render(&mut app, 80, 20);
    assert!(
        screen.contains("I'll check the implementation."),
        "{screen}"
    );
    assert!(!screen.contains("computing"), "{screen}");
}

#[tokio::test]
async fn computing_without_a_summary_disappears_on_commit_and_replay() {
    let mut app = fixture();
    start_chat(&mut app);
    let event = |kind| ServerEvent::Agent(AgentEvent::new(ThreadId(1), kind));
    let messages = [
        Message::assistant("answer").with_usage(Usage {
            reasoning_tokens: Some(1284),
            ..Usage::default()
        }),
        Message::assistant("no reasoning"),
    ];
    for message in &messages {
        app.receive(event(EventKind::ReasoningRequested));
        assert!(render(&mut app, 80, 20).contains("☾ computing"));
        assert!(app.transcript.visible_toggles(20).next().is_none());
        app.receive(event(EventKind::Committed {
            content: message.clone(),
        }));
        let screen = render(&mut app, 80, 20);
        assert!(!screen.contains("computing"), "{screen}");
    }
    app.transcript.reset(History::from_messages(messages));
    let screen = render(&mut app, 80, 20);
    assert!(screen.contains("answer"));
    assert!(!screen.contains("computing"), "{screen}");
}

#[tokio::test]
async fn reasoning_scrolls_inside_chat_and_stays_open_on_commit() {
    use MouseEventKind::{ScrollDown, ScrollUp};
    use celeste_core::{Part, Role};

    let mut app = fixture();
    start_chat(&mut app);
    app.transcript.commit(Message::user("history\n".repeat(30)));
    let event = |kind| ServerEvent::Agent(AgentEvent::new(ThreadId(1), kind));
    let text = (1..=14)
        .map(|number| format!("step {number:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    app.receive(event(EventKind::ReasoningRequested));
    app.receive(event(EventKind::Delta {
        delta: Delta::reasoning(&text),
    }));
    let screen = render(&mut app, 64, 24);
    assert!(!screen.contains("step"));
    assert_eq!(screen.matches("☾ computing").count(), 1, "{screen}");
    app.handle(click(&screen, "☾ computing ▸")).await.unwrap();
    let screen = render(&mut app, 64, 24);
    assert_eq!(screen.matches("step").count(), 10);
    assert!(screen.contains("step 01") && !screen.contains("step 11"));
    let outer_top = app.transcript.max_top;
    app.handle(mouse_at(&screen, "step 05", ScrollDown))
        .await
        .unwrap();
    let screen = render(&mut app, 64, 24);
    assert!(screen.contains("step 13") && !screen.contains("step 03"));
    assert_eq!(app.transcript.max_top, outer_top);
    assert_eq!(app.transcript.top, None);
    app.receive(event(EventKind::Committed {
        content: Message::new(
            Role::Assistant,
            vec![Part::reasoning(text), Part::text("answer")],
        ),
    }));
    let screen = render(&mut app, 64, 24);
    assert_eq!(screen.matches("✦ computing ▾").count(), 1);
    assert!(screen.contains("step 13") && screen.contains("answer"));
    app.handle(mouse_at(&screen, "step 13", ScrollUp))
        .await
        .unwrap();
    let screen = render(&mut app, 64, 24);
    assert!(screen.contains("step 01"));
    assert_eq!(app.transcript.top, None);
    app.handle(mouse_at(&screen, "step 05", ScrollUp))
        .await
        .unwrap();
    assert!(app.transcript.top.is_some());
    let screen = render(&mut app, 64, 24);
    app.handle(click(&screen, "step 10")).await.unwrap();
    let screen = render(&mut app, 64, 24);
    assert!(screen.contains("✦ computing ▸") && !screen.contains("step"));
}

#[tokio::test]
async fn reasoning_entries_toggle_independently_and_reflow_on_resize() {
    use celeste_core::{Part, Role};

    let mut app = fixture();
    start_chat(&mut app);
    app.transcript.reset(History::from_messages([Message::new(
        Role::Assistant,
        vec![
            Part::reasoning(" \n"),
            Part::reasoning("first"),
            Part::reasoning("second\n".repeat(14)),
        ],
    )]));
    let screen = render(&mut app, 64, 24);
    assert_eq!(screen.matches("✦ computing").count(), 2);
    app.handle(click(&screen, "✦ computing")).await.unwrap();
    let screen = render(&mut app, 64, 24);
    assert!(screen.contains("first") && !screen.contains("second"));
    let second = app.toggle_rows.last().unwrap().0;
    app.handle(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: second.right() - 1,
        row: second.y,
        modifiers: KeyModifiers::NONE,
    }))
    .await
    .unwrap();
    let screen = render(&mut app, 64, 24);
    assert!(screen.contains("first") && screen.contains("second"));
    let screen = render(&mut app, 32, 10);
    assert_eq!(screen.matches("second").count(), app.page_height);
    app.handle(click(&screen, "second")).await.unwrap();
    let screen = render(&mut app, 64, 24);
    assert!(screen.contains("first") && !screen.contains("second"));
}

#[tokio::test]
async fn tool_rows_toggle_independently_across_results_resize_and_reused_ids() {
    let mut app = fixture();
    start_chat(&mut app);
    app.transcript.commit(Message::tool_use(vec![
        ToolCall::new("a", "read", json!({"path":"first.txt"})),
        ToolCall::new("b", "bash", json!({"command":"false"})),
    ]));
    let failed = ToolResult::new("b", "bash", Err("exit code 1"));
    app.receive(ServerEvent::Agent(AgentEvent::new(
        ThreadId(1),
        EventKind::ToolFinished(failed.clone()),
    )));
    let screen = render(&mut app, 64, 24);
    assert!(screen.contains("✧ read first.txt"));
    assert!(!screen.contains("exit code"));
    app.handle(click(&screen, "false")).await.unwrap();
    let screen = render(&mut app, 64, 24);
    assert!(screen.contains("false") && screen.contains("exit code 1"));
    assert!(!screen.contains("contents"));
    app.transcript.commit(Message::answers(vec![
        failed,
        ToolResult::ok("a", "read", ToolOutput::text("contents")),
    ]));
    app.transcript.commit(Message::tool_use(vec![ToolCall::new(
        "b",
        "bash",
        json!({"command":"pwd"}),
    )]));
    let screen = render(&mut app, 48, 24);
    assert!(screen.contains("✧ bash pwd"));
    assert!(screen.contains("✕ bash false"));
    assert!(screen.contains("\"command\": \"false\""));
    assert!(!screen.contains("contents"));
    app.handle(click(&screen, "read first.txt")).await.unwrap();
    let screen = render(&mut app, 48, 24);
    assert!(screen.contains("first.txt") && screen.contains("contents"));
    assert!(screen.find("contents").unwrap() < screen.find("✕ bash").unwrap());
    app.handle(click(&screen, "✕ bash")).await.unwrap();
    let screen = render(&mut app, 48, 24);
    assert!(!screen.contains("exit code 1"));
    assert!(screen.contains("contents"));
    app.handle(click(&screen, "first.txt")).await.unwrap();
    let screen = render(&mut app, 48, 24);
    assert!(screen.contains("✦ read first.txt") && !screen.contains("contents"));
}

#[tokio::test]
async fn expanding_a_long_result_at_the_bottom_keeps_its_header_visible() {
    let mut app = fixture();
    start_chat(&mut app);
    app.transcript.commit(Message::user("history\n".repeat(20)));
    app.transcript.commit(Message::tool_use(vec![ToolCall::new(
        "one",
        "read",
        json!({"path":"large"}),
    )]));
    app.transcript.commit(Message::answers(vec![ToolResult::ok(
        "one",
        "read",
        ToolOutput::text("output\n".repeat(25)),
    )]));
    let screen = render(&mut app, 44, 12);
    app.handle(click(&screen, "✦ read")).await.unwrap();
    let screen = render(&mut app, 44, 12);
    assert!(screen.lines().any(|line| line.trim_end() == "✦ read large"));
    assert!(screen.contains("output"));
    app.handle(key(KeyCode::PageDown)).await.unwrap();
    let screen = render(&mut app, 44, 12);
    assert!(!screen.contains("✦ read"));
    app.handle(click(&screen, "output")).await.unwrap();
    let screen = render(&mut app, 44, 12);
    assert!(screen.contains("✦ read large") && !screen.contains("output"));
}

#[tokio::test]
async fn switching_threads_and_reconnecting_refresh_stale_approval_settings() {
    use celeste_core::ScriptedModel;
    use celeste_server::Server;
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let listener = Server::load_or_init_in(dir.path())
        .unwrap()
        .with_configured_workspace()
        .unwrap()
        .with_resolver(|_, _| Ok(Arc::new(ScriptedModel::new(vec![]))))
        .bind()
        .await
        .unwrap();
    let client = Client::local_in(dir.path()).unwrap();
    let server = tokio::spawn(listener.serve());
    let workspace = client.create_workspace(project.path()).await.unwrap();
    let mut app = App::new(
        client.clone(),
        SessionOptions::new("scripted", "scripted"),
        workspace,
    );
    enter(&mut app, "/new").await;
    let id = app.session.as_ref().unwrap().id;
    client.set_auto_approve(id, true).await.unwrap();
    type_text(&mut app, "keep draft").await;
    let err = app.handle(key(KeyCode::Enter)).await.unwrap_err();
    assert!(err.to_string().contains("turned on elsewhere"));
    assert!(app.auto_approve());
    assert_eq!(app.input.take(), "keep draft");
    let main = app.thread.unwrap();

    enter(&mut app, "/back").await;
    client.set_auto_approve(id, false).await.unwrap();
    app.handle(key(KeyCode::Enter)).await.unwrap();
    assert_eq!(app.thread, Some(main));
    assert!(!app.auto_approve());

    enter(&mut app, "/threads").await;
    client.set_auto_approve(id, true).await.unwrap();
    app.handle(key(KeyCode::Enter)).await.unwrap();
    assert_ne!(app.thread, Some(main));
    assert!(app.auto_approve());

    enter(&mut app, "/threads").await;
    client.set_auto_approve(id, false).await.unwrap();
    app.handle(key(KeyCode::Up)).await.unwrap();
    app.handle(key(KeyCode::Enter)).await.unwrap();
    assert_eq!(app.thread, Some(main));
    assert!(!app.auto_approve());

    app.disconnected("offline".into());
    client.set_auto_approve(id, true).await.unwrap();
    app.reconnect(client).await.unwrap();
    assert_eq!(app.thread, Some(main));
    assert!(app.auto_approve());
    server.abort();
}

#[tokio::test]
async fn settings_applied_after_a_round_clear_the_waiting_notice() {
    use celeste_core::Script;

    let dir = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let (client, server) = scripted_server(&dir, vec![Script::hanging("partial")]).await;
    let workspace = client.create_workspace(project.path()).await.unwrap();
    let mut app = App::new(client.clone(), fixture().options, workspace);
    enter(&mut app, "/new").await;
    enter(&mut app, "first").await;
    while app.transcript.streaming.is_empty() {
        let event = next_event(&mut app).await;
        app.receive(event);
    }
    enter(&mut app, "/model scripted:next").await;
    let screen = render(&mut app, 96, 24);
    assert!(
        screen.contains("Settings will change after this round"),
        "{screen}"
    );
    let thread = app.live.as_ref().unwrap().id();
    app.receive(ServerEvent::Agent(AgentEvent::new(
        thread,
        EventKind::Configured {
            model: "next".into(),
            provider: "scripted".into(),
            context_window: None,
            reasoning: None,
        },
    )));
    let screen = render(&mut app, 96, 24);
    assert!(!screen.contains("Settings will change"), "{screen}");
    assert_eq!(
        screen.matches("Model: scripted next default").count(),
        1,
        "{screen}"
    );
    assert_eq!(app.options.model, "next");
    server.abort();
}

#[test]
fn model_and_reasoning_changes_are_notices_not_transcript_rows() {
    let mut app = fixture();
    start_chat(&mut app);
    let event = |kind| ServerEvent::Agent(AgentEvent::new(ThreadId(1), kind));
    app.receive(event(EventKind::Configured {
        model: "new".into(),
        provider: "provider".into(),
        context_window: Some(8192),
        reasoning: Some(Reasoning::High),
    }));
    let screen = render(&mut app, 96, 24);
    assert!(screen.contains("Model: provider:new"), "{screen}");
    assert!(screen.contains("Reasoning: high"), "{screen}");
    assert!(!screen.contains("· model"), "{screen}");

    app.receive(event(EventKind::Configured {
        model: "new".into(),
        provider: "provider".into(),
        context_window: Some(8192),
        reasoning: Some(Reasoning::Low),
    }));
    let screen = render(&mut app, 96, 24);
    assert!(screen.contains("Reasoning: low"), "{screen}");
    assert_eq!(screen.matches("Model:").count(), 1, "{screen}");
}

#[test]
fn live_events_replace_deltas_and_update_authoritative_settings() {
    let mut app = fixture();
    app.session = Some(SessionInfo {
        id: 42,
        workspace_id: app.workspace.id,
        main_thread_id: None,
        title: "New session".into(),
        auto_approve: false,
    });
    app.thread = Some(ThreadId(1));
    let event = |kind| ServerEvent::Agent(AgentEvent::new(ThreadId(1), kind));
    app.receive(event(EventKind::Delta {
        delta: Delta::text("preview"),
    }));
    assert!(render(&mut app, 96, 25).contains("preview"));
    app.receive(event(EventKind::Committed {
        content: Message::new(
            celeste_core::Role::Assistant,
            vec![celeste_core::Part::text("answer")],
        ),
    }));
    app.receive(event(EventKind::Configured {
        provider: "other".into(),
        model: "latest".into(),
        context_window: Some(8192),
        reasoning: Some(Reasoning::High),
    }));
    let screen = render(&mut app, 96, 25);
    assert!(screen.contains("latest") && screen.contains("high"));
    assert!(screen.contains("answer"));
    assert!(!screen.contains("preview"));
    app.disconnected("server ended".into());
    assert!(render(&mut app, 72, 24).contains("/reconnect"));
}

#[tokio::test]
async fn resized_views_stay_within_terminal() {
    let mut app = fixture();
    for (w, h) in [(1, 1), (32, 10), (48, 14), (120, 36), (210, 46)] {
        render(&mut app, w, h);
    }
    type_text(&mut app, "/").await;
    for (w, h) in [(1, 1), (32, 10), (48, 14), (120, 36), (210, 46)] {
        render(&mut app, w, h);
    }
}

#[tokio::test]
async fn pending_status_does_not_pause_stream_or_composer() {
    let mut app = fixture();
    app.session = Some(SessionInfo {
        id: 7,
        workspace_id: app.workspace.id,
        main_thread_id: None,
        title: "Session".into(),
        auto_approve: false,
    });
    app.thread = Some(ThreadId(9));
    let delta = |text: &str| {
        ServerEvent::Agent(AgentEvent::new(
            ThreadId(9),
            EventKind::Delta {
                delta: Delta::text(text),
            },
        ))
    };
    app.receive(delta("working"));
    enter(&mut app, "draft /status").await;
    assert!(app.status_pending());
    type_text(&mut app, "continued").await;
    app.receive(delta(" more"));
    let report = celeste_client::StatusReport {
        summary: "Current progress".into(),
        completed: vec![],
        in_progress: vec![],
        blockers: vec![],
        next_steps: vec![],
    };
    app.receive(ServerEvent::Item(ServerItem::Custom(
        ServerExtension::Status(StatusRecord::Requested { id: StatusId(0) }),
    )));
    app.finish_status(Ok(report.clone()));
    app.receive(ServerEvent::Item(ServerItem::Custom(
        ServerExtension::Status(StatusRecord::Received {
            id: StatusId(0),
            report,
        }),
    )));
    assert!(app.busy());
    assert_eq!(app.transcript.streaming, "working more");
    assert_eq!(app.input.take(), "draft continued");
    assert!(render(&mut app, 96, 24).contains("Current progress"));
}

#[tokio::test]
async fn pending_status_uses_the_notice_slot() {
    let mut app = fixture();
    start_chat(&mut app);
    app.thread = Some(ThreadId(9));
    enter(&mut app, "/status").await;
    assert!(app.status_pending());
    app.receive(ServerEvent::Item(ServerItem::Custom(
        ServerExtension::Status(StatusRecord::Requested { id: StatusId(0) }),
    )));
    assert!(render(&mut app, 80, 20).contains("✧ status"));

    // Typing does not cancel the request or clear the pending status row.
    type_text(&mut app, "x").await;
    assert!(app.status_pending());
    assert!(render(&mut app, 80, 20).contains("✧ status"));

    app.finish_status(Err(celeste_client::Error::Server("offline".into())));
    assert!(!app.status_pending());
    assert!(render(&mut app, 80, 20).contains("Status unavailable: server: offline"));
}

#[tokio::test]
async fn finishing_status_clears_only_the_pending_notice() {
    let report = || celeste_client::StatusReport {
        summary: String::new(),
        completed: vec![],
        in_progress: vec![],
        blockers: vec![],
        next_steps: vec![],
    };
    let mut app = fixture();
    start_chat(&mut app);
    app.thread = Some(ThreadId(9));

    enter(&mut app, "/status").await;
    app.receive(ServerEvent::Item(ServerItem::Custom(
        ServerExtension::Status(StatusRecord::Requested { id: StatusId(0) }),
    )));
    assert!(render(&mut app, 80, 20).contains("✧ status"));
    app.finish_status(Ok(report()));
    assert!(!app.status_pending());

    enter(&mut app, "/status").await;
    app.error("Something else".into());
    app.finish_status(Ok(report()));
    let screen = render(&mut app, 80, 20);
    assert!(screen.contains("Something else"));
}

#[tokio::test]
async fn compact_list_keeps_terminal_background_and_inline_commands() {
    use ratatui::style::Color;

    let mut app = fixture();
    app.sessions.push(SessionInfo {
        id: 1,
        workspace_id: app.workspace.id,
        main_thread_id: None,
        title: "Review notes".into(),
        auto_approve: false,
    });
    type_text(&mut app, "abc").await;
    app.handle(Event::Paste("hello".into())).await.unwrap();
    assert!(app.input.is_empty());
    let list = render(&mut app, 64, 12);
    assert_eq!(
        list.lines().next().unwrap().trim_end(),
        "✦ Celeste ⋆ Model: provider model default ⋆ Worker: off"
    );
    assert!(list.lines().nth(1).unwrap().trim().is_empty());
    assert!(!list.contains("/project"));
    assert!(list.lines().last().unwrap().trim().is_empty());
    type_text(&mut app, "dy").await;
    assert!(app.deleting.is_some());
    type_text(&mut app, "n").await;
    assert!(app.deleting.is_none());
    type_text(&mut app, "/x").await;
    assert!(app.deleting.is_none());
    app.handle(key(KeyCode::Esc)).await.unwrap();
    assert_eq!(render(&mut app, 64, 12), list);
    type_text(&mut app, "/ses").await;
    let screen = render(&mut app, 64, 12);
    assert!(screen.contains("Review notes") && screen.contains("/sessions"));
    let mut terminal = Terminal::new(TestBackend::new(64, 12)).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let cells = terminal.backend().buffer().content();
    assert!(cells.iter().all(|cell| cell.bg == Color::Reset));
    assert_eq!(cells[0].fg, crate::theme::accent());
}

#[tokio::test]
async fn deletion_dialog_matches_approval_controls_and_can_be_cancelled() {
    let mut app = fixture();
    app.sessions.push(SessionInfo {
        id: 1,
        workspace_id: app.workspace.id,
        main_thread_id: None,
        title: "Review notes".into(),
        auto_approve: false,
    });
    type_text(&mut app, "d").await;
    let screen = render(&mut app, 80, 20);
    assert!(
        screen
            .lines()
            .any(|row| row.contains("╭ ✦ Delete session? ✦ "))
    );
    assert!(screen.contains("Deletes the session and all of its threads"));
    assert!(screen.contains("#1 · Review notes"));
    assert!(screen.contains("[Delete Y]  [Cancel N / Esc]"));
    app.handle(click(&screen, "Cancel N / Esc")).await.unwrap();
    assert!(app.deleting.is_none());
    assert!(!render(&mut app, 80, 20).contains("Delete session?"));
}

#[tokio::test]
async fn queued_messages_render_above_the_notice_and_clear_from_a_button() {
    use celeste_core::Script;

    let dir = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let (client, server) = scripted_server(
        &dir,
        vec![Script::hanging("partial"), Script::says("unused")],
    )
    .await;
    let workspace = client.create_workspace(project.path()).await.unwrap();
    let mut app = App::new(client.clone(), fixture().options, workspace);
    enter(&mut app, "/new").await;
    enter(&mut app, "first").await;
    while app.transcript.streaming.is_empty() {
        let event = next_event(&mut app).await;
        app.receive(event);
    }
    enter(&mut app, "/queue second").await;
    while app.pending.is_empty() {
        let event = next_event(&mut app).await;
        app.receive(event);
    }
    assert_eq!(app.pending[0].text, "second");
    assert_eq!(app.pending[0].kind, PendingKind::Say);
    let screen = render(&mut app, 96, 24);
    assert!(screen.contains("queued second"), "{screen}");
    assert!(screen.contains("[×]"), "{screen}");

    // `/queue` offers the same clear action from the keyboard.
    enter(&mut app, "/queue").await;
    let menu = render(&mut app, 96, 24);
    assert!(menu.contains("Pending messages"), "{menu}");
    assert!(menu.contains("queued · second"), "{menu}");
    app.handle(key(KeyCode::Delete)).await.unwrap();
    while !app.pending.is_empty() {
        let event = next_event(&mut app).await;
        app.receive(event);
    }

    enter(&mut app, "/queue third").await;
    while app.pending.is_empty() {
        let event = next_event(&mut app).await;
        app.receive(event);
    }
    let screen = render(&mut app, 96, 24);
    assert!(screen.contains("queued third"), "{screen}");
    let button = click(&screen, "[×]");
    app.handle(button).await.unwrap();
    while !app.pending.is_empty() {
        let event = next_event(&mut app).await;
        app.receive(event);
    }
    let screen = render(&mut app, 96, 24);
    assert!(!screen.contains("queued third"), "{screen}");
    server.abort();
}

#[tokio::test]
async fn mid_turn_messages_steer_by_default_and_the_steer_command_still_works() {
    use celeste_core::Role;
    use celeste_core::Script;

    let dir = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let (client, server) = scripted_server(
        &dir,
        vec![
            Script::hanging("partial"),
            Script::says("steered"),
            Script::hanging("another partial"),
            Script::says("steered again"),
        ],
    )
    .await;
    let workspace = client.create_workspace(project.path()).await.unwrap();
    let mut app = App::new(client.clone(), fixture().options, workspace);
    enter(&mut app, "/new").await;
    enter(&mut app, "first").await;
    while app.transcript.streaming.is_empty() {
        let event = next_event(&mut app).await;
        app.receive(event);
    }
    enter(&mut app, "change course").await;
    let mut user_commits = vec![];
    loop {
        let event = next_event(&mut app).await;
        let mut idle = false;
        if let ServerEvent::Agent(agent) = &event {
            match &agent.kind {
                EventKind::Committed { content } if content.role == Role::User => {
                    user_commits.push(content.text());
                }
                EventKind::Idle { .. } => idle = true,
                EventKind::Failed { error } => panic!("{error}"),
                _ => (),
            }
        }
        app.receive(event);
        if idle {
            break;
        }
    }
    assert_eq!(user_commits, ["change course"]);
    let screen = render(&mut app, 96, 24);
    assert!(
        screen.contains("change course") && screen.contains("steered"),
        "{screen}"
    );

    enter(&mut app, "second").await;
    while app.transcript.streaming.is_empty() {
        let event = next_event(&mut app).await;
        app.receive(event);
    }
    enter(&mut app, "/steer change again").await;
    let mut user_commits = vec![];
    loop {
        let event = next_event(&mut app).await;
        let mut idle = false;
        if let ServerEvent::Agent(agent) = &event {
            match &agent.kind {
                EventKind::Committed { content } if content.role == Role::User => {
                    user_commits.push(content.text());
                }
                EventKind::Idle { .. } => idle = true,
                EventKind::Failed { error } => panic!("{error}"),
                _ => (),
            }
        }
        app.receive(event);
        if idle {
            break;
        }
    }
    assert_eq!(user_commits, ["change again"]);
    let screen = render(&mut app, 96, 24);
    assert!(
        screen.contains("change again") && screen.contains("steered again"),
        "{screen}"
    );
    server.abort();
}

#[tokio::test]
async fn steer_commands_interject_into_the_running_turn() {
    use celeste_core::Role;
    use celeste_core::Script;

    let dir = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let (client, server) = scripted_server(
        &dir,
        vec![Script::hanging("partial"), Script::says("steered")],
    )
    .await;
    let workspace = client.create_workspace(project.path()).await.unwrap();
    let mut app = App::new(client.clone(), fixture().options, workspace);
    enter(&mut app, "/new").await;
    enter(&mut app, "first").await;
    while app.transcript.streaming.is_empty() {
        let event = next_event(&mut app).await;
        app.receive(event);
    }
    enter(&mut app, "/steer change course").await;
    let mut user_commits = vec![];
    loop {
        let event = next_event(&mut app).await;
        let mut idle = false;
        if let ServerEvent::Agent(agent) = &event {
            match &agent.kind {
                EventKind::Committed { content } if content.role == Role::User => {
                    user_commits.push(content.text());
                }
                EventKind::Idle { .. } => idle = true,
                EventKind::Failed { error } => panic!("{error}"),
                _ => (),
            }
        }
        app.receive(event);
        if idle {
            break;
        }
    }
    assert_eq!(user_commits, ["change course"]);
    let screen = render(&mut app, 96, 24);
    assert!(
        screen.contains("change course") && screen.contains("steered"),
        "{screen}"
    );
    server.abort();
}

#[tokio::test]
async fn ctrl_c_cancels_once_then_quits_and_retry_resumes_the_turn() {
    use celeste_core::Role;
    use celeste_core::Script;

    let dir = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let (client, server) =
        scripted_server(&dir, vec![Script::hanging("partial"), Script::says("done")]).await;
    let workspace = client.create_workspace(project.path()).await.unwrap();
    let mut app = App::new(client.clone(), fixture().options, workspace);
    enter(&mut app, "/new").await;
    enter(&mut app, "first").await;
    while app.transcript.streaming.is_empty() {
        let event = next_event(&mut app).await;
        app.receive(event);
    }
    app.handle(ctrl('c')).await.unwrap();
    assert!(!app.quit && app.busy());
    assert!(matches!(
        &app.notice,
        Some(Notice::Note(message)) if message.contains("Ctrl-C again")
    ));
    until_idle(&mut app).await;
    assert!(!app.busy() && app.pending.is_empty() && app.retryable);
    let screen = render(&mut app, 96, 24);
    assert!(screen.contains("Turn cancelled · /retry"), "{screen}");

    enter(&mut app, "/retry").await;
    let mut user_commits = 0;
    let mut assistant_commits = vec![];
    loop {
        let event = next_event(&mut app).await;
        let mut idle = false;
        if let ServerEvent::Agent(agent) = &event {
            match &agent.kind {
                EventKind::Committed { content } if content.role == Role::User => {
                    user_commits += 1;
                }
                EventKind::Committed { content } if content.role == Role::Assistant => {
                    assistant_commits.push(content.text());
                }
                EventKind::Idle { .. } => idle = true,
                EventKind::Failed { error } => panic!("{error}"),
                _ => (),
            }
        }
        app.receive(event);
        if idle {
            break;
        }
    }
    assert_eq!(user_commits, 0);
    assert_eq!(assistant_commits, ["done"]);
    server.abort();
}

#[tokio::test]
async fn a_second_ctrl_c_quits_while_cancellation_is_in_flight() {
    let mut app = fixture();
    start_chat(&mut app);
    app.started = Some(std::time::Instant::now());
    app.handle(ctrl('c')).await.unwrap();
    assert!(!app.quit);
    app.handle(ctrl('c')).await.unwrap();
    assert!(app.quit);
}

#[test]
fn approval_dialog_groups_sections_and_drops_gaps_when_tight() {
    let mut app = fixture();
    start_chat(&mut app);
    app.receive(ServerEvent::Approval(Approval {
        subagent: Some("w1".into()),
        id: 7,
        call: ToolCall::new(
            "a",
            "write",
            json!({"path": "src/main.rs", "content": "payload"}),
        ),
        reason: Some("writes outside workspace".into()),
    }));
    let screen = render(&mut app, 96, 24);
    assert_eq!(app.reviewed, Some(7), "{screen}");
    let inner: Vec<&str> = screen.lines().filter_map(dialog_row).collect();
    let at = |needle: &str| {
        inner
            .iter()
            .position(|row| row.contains(needle))
            .unwrap_or_else(|| panic!("{needle:?} missing from:\n{screen}"))
    };
    // Wrapped lines within a section stay tight, while sections and actions
    // are separated by one blank row.
    assert!(inner[at("Creates or overwrites") + 1].starts_with("can be lost"));
    assert_eq!(inner[at("can be lost") + 1], "");
    assert!(inner[at("Worker: w1") + 1].starts_with("Reviewer:"));
    assert_eq!(inner[at("Reviewer:") + 1], "");
    assert!(inner[at("Path:") + 1].contains("\"content\""));
    assert_eq!(inner[at("\"content\"") + 1], "");
    assert!(inner[at("[Approve Ctrl-Y]")].contains("[Deny Ctrl-N]"));

    // When the content fills the dialog, gaps go away without hiding content
    // or requiring a scroll before approval.
    let screen = render(&mut app, 68, 20);
    assert_eq!(app.reviewed, Some(7), "{screen}");
    let inner: Vec<&str> = screen.lines().filter_map(dialog_row).collect();
    let at = |needle: &str| {
        inner
            .iter()
            .position(|row| row.contains(needle))
            .unwrap_or_else(|| panic!("{needle:?} missing from:\n{screen}"))
    };
    assert_eq!(inner[at("can be lost") + 1], "Worker: w1");
    assert_eq!(
        inner[at("\"content\"") + 1],
        "[Approve Ctrl-Y]  [Deny Ctrl-N]"
    );
}

#[tokio::test]
async fn deletion_dialog_groups_sections_and_drops_gaps_when_tight() {
    let mut app = fixture();
    app.sessions.push(SessionInfo {
        id: 1,
        workspace_id: app.workspace.id,
        main_thread_id: None,
        title: "Review notes".into(),
        auto_approve: false,
    });
    type_text(&mut app, "d").await;
    let screen = render(&mut app, 80, 20);
    let inner: Vec<&str> = screen.lines().filter_map(dialog_row).collect();
    let at = |needle: &str| {
        inner
            .iter()
            .position(|row| row.contains(needle))
            .unwrap_or_else(|| panic!("{needle:?} missing from:\n{screen}"))
    };
    assert_eq!(inner[at("Deletes the session") + 1], "");
    assert_eq!(inner[at("#1 · Review notes") + 1], "");
    assert!(inner[at("[Delete Y]")].contains("[Cancel N / Esc]"));

    // A short terminal drops the blank rows but keeps both the risk text and
    // target visible above the actions.
    let mut app = fixture();
    start_chat(&mut app);
    app.deleting = Some(crate::app::Deletion::Thread {
        id: ThreadId(2),
        title: "Notes".into(),
    });
    let screen = render(&mut app, 60, 14);
    let inner: Vec<&str> = screen.lines().filter_map(dialog_row).collect();
    let at = |needle: &str| {
        inner
            .iter()
            .position(|row| row.contains(needle))
            .unwrap_or_else(|| panic!("{needle:?} missing from:\n{screen}"))
    };
    assert_eq!(
        inner[at("Deletes this thread") + 1],
        "#2 · Notes",
        "{screen}"
    );
    assert_eq!(
        inner[at("#2 · Notes") + 1],
        "[Delete Y]  [Cancel N / Esc]",
        "{screen}"
    );
}
